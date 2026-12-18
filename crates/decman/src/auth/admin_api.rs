//! Bearer tokens for the participant Admin API.
//!
//! A participant can require a JWT on its Admin API, and Splice 0.11.0 turns
//! that on by default. DecMan then gets a token with the OAuth2
//! client-credentials grant and sends it on every Admin API call. The
//! settings take the same kinds of value as the validator app's
//! `splice-app-validator-participant-admin-api-auth` secret.

use std::{
    fmt::{self, Write as _},
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use tokio::{sync::Mutex, time::Instant};
use tonic::{
    body::Body,
    codegen::{BoxFuture, Service, StdError, http},
    transport::Channel,
};

use super::{TOKEN_REQUEST_TIMEOUT, truncate_for_log, validators::rewrite_authority};
use crate::error::Result;

/// How long to keep a token when neither the response's `expires_in` nor a
/// JWT `exp` gives its lifetime.
const UNKNOWN_LIFETIME: Duration = Duration::from_secs(60);

/// The longest lifetime DecMan believes. A larger `expires_in` is cut to this,
/// so a bogus value cannot overflow the clock.
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// The most time before expiry at which a token is replaced. A short-lived
/// token is replaced at half its lifetime instead, so it is never sent with
/// almost no time left.
const MAX_REFRESH_MARGIN: Duration = Duration::from_secs(60);

/// How long DecMan waits before it asks the IdP again, after a failed refresh
/// or after the IdP issued a token that has already expired. DecMan keeps
/// using the token it has meanwhile, so it does not ask on every call.
const IDP_RETRY_DELAY: Duration = Duration::from_secs(5);

/// The OAuth2 client that DecMan logs in as for the Admin API.
pub struct AdminApiAuthConfig {
    /// The IdP's OIDC discovery document,
    /// `<authority>/.well-known/openid-configuration`.
    pub well_known_url: String,
    pub client_id: String,
    pub client_secret: String,
    /// Must match the participant's `adminApi.auth.targetAudience`.
    pub audience: String,
    /// Space-separated scopes, for an IdP that needs them.
    pub scope: Option<String>,
}

/// The `DECPM_CANTON_ADMIN_AUTH_*` settings as the operator gave them.
#[derive(Default)]
pub struct AdminApiAuthSettings<'a> {
    pub url: Option<&'a str>,
    pub client_id: Option<&'a str>,
    pub client_secret: Option<&'a str>,
    pub audience: Option<&'a str>,
    pub scope: Option<&'a str>,
}

impl AdminApiAuthConfig {
    /// The credentials, or `None` when the operator set none of them.
    ///
    /// A blank value counts as unset, because a manifest often keeps a
    /// variable with an empty value. A trailing line break is dropped, because
    /// a Kubernetes Secret made with `echo` adds one and no real value ends in
    /// one. Every other byte is kept, so a secret with spaces at either end
    /// reaches the IdP unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error naming the missing variables when only some of the
    /// four required ones are set, or when only the scope is set. Half a
    /// credential would otherwise fail later, on the first Admin API call.
    pub fn from_settings(settings: AdminApiAuthSettings<'_>) -> Result<Option<Self>> {
        fn given(value: Option<&str>) -> Option<&str> {
            value
                .map(|v| v.trim_end_matches(['\r', '\n']))
                .filter(|v| !v.trim().is_empty())
        }
        let required = [
            ("DECPM_CANTON_ADMIN_AUTH_URL", given(settings.url)),
            (
                "DECPM_CANTON_ADMIN_AUTH_CLIENT_ID",
                given(settings.client_id),
            ),
            (
                "DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET",
                given(settings.client_secret),
            ),
            ("DECPM_CANTON_ADMIN_AUTH_AUDIENCE", given(settings.audience)),
        ];
        let scope = given(settings.scope);

        match required.map(|(_, value)| value) {
            [
                Some(well_known_url),
                Some(client_id),
                Some(client_secret),
                Some(audience),
            ] => Ok(Some(Self {
                well_known_url: well_known_url.to_string(),
                client_id: client_id.to_string(),
                client_secret: client_secret.to_string(),
                audience: audience.to_string(),
                scope: scope.map(str::to_string),
            })),
            [None, None, None, None] if scope.is_none() => Ok(None),
            _ => {
                let missing: Vec<&str> = required
                    .iter()
                    .filter(|(_, value)| value.is_none())
                    .map(|(name, _)| *name)
                    .collect();
                bail!(
                    "Canton Admin API auth is half configured. Set {missing} as well, or unset every \
                     DECPM_CANTON_ADMIN_AUTH_* variable",
                    missing = missing.join(", ")
                )
            }
        }
    }
}

impl fmt::Debug for AdminApiAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminApiAuthConfig")
            .field("well_known_url", &self.well_known_url)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("audience", &self.audience)
            .field("scope", &self.scope)
            .finish()
    }
}

#[derive(Deserialize)]
struct DiscoveryDocument {
    token_endpoint: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Option<u64>,
}

/// An RFC 6749 error reply.
#[derive(Deserialize)]
struct OAuthError {
    error: String,
    error_description: Option<String>,
}

struct CachedToken {
    value: String,
    refresh_at: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct State {
    token_endpoint: Option<String>,
    token: Option<CachedToken>,
}

/// Gets and caches the Admin API token. Clones of the node config share one
/// instance, so the whole node asks the IdP once per token lifetime.
pub struct AdminApiAuth {
    config: AdminApiAuthConfig,
    http: reqwest::Client,
    /// One lock for the whole fetch, so concurrent calls wait for a single
    /// request to the IdP instead of each sending their own.
    state: Mutex<State>,
}

impl fmt::Debug for AdminApiAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminApiAuth")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AdminApiAuth {
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be built.
    pub fn new(config: AdminApiAuthConfig) -> Result<Self> {
        // A redirect would re-send the form, secret included, to whatever
        // host the IdP or a proxy names, even over plain http.
        let http = reqwest::Client::builder()
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building the HTTP client for Admin API tokens")?;
        Ok(Self {
            config,
            http,
            state: Mutex::new(State::default()),
        })
    }

    /// A token that is valid for at least the refresh margin. For a few
    /// seconds it can also be one that the IdP failed to replace, or one
    /// that arrived already expired.
    ///
    /// # Errors
    ///
    /// Returns an error if the IdP cannot be reached or refuses the client,
    /// and no valid token is left.
    pub async fn token(&self) -> Result<String> {
        let mut state = self.state.lock().await;
        if let Some(token) = &state.token
            && Instant::now() < token.refresh_at
        {
            return Ok(token.value.clone());
        }

        match self.fetch(&mut state).await {
            Ok(value) => Ok(value),
            Err(e) => {
                let now = Instant::now();
                match &mut state.token {
                    Some(token) if now < token.expires_at => {
                        tracing::warn!(
                            client_id = %self.config.client_id,
                            "Could not replace the Canton Admin API token, so DecMan keeps \
                             using the current one until it expires: {e:#}"
                        );
                        token.refresh_at = (now + IDP_RETRY_DELAY).min(token.expires_at);
                        Ok(token.value.clone())
                    }
                    _ => Err(e),
                }
            }
        }
    }

    async fn fetch(&self, state: &mut State) -> Result<String> {
        let endpoint = match &state.token_endpoint {
            Some(endpoint) => endpoint.clone(),
            None => {
                let endpoint = self.discover_token_endpoint().await?;
                state.token_endpoint = Some(endpoint.clone());
                endpoint
            }
        };
        let fetched_at = Instant::now();
        let response = self.request_token(&endpoint).await?;
        let value = response.access_token;
        if state.token.is_none() {
            self.log_identity(&value);
        }
        // `expires_in` is optional in RFC 6749. A JWT still carries its own
        // lifetime, which beats a guess.
        let expires_in = response.expires_in.or_else(|| jwt_lifetime(&value));
        tracing::debug!(
            client_id = %self.config.client_id,
            lifetime_secs = lifetime(expires_in).as_secs(),
            "Got a Canton Admin API token"
        );
        if expires_in == Some(0) {
            tracing::warn!(
                client_id = %self.config.client_id,
                "The IdP issued a Canton Admin API token that has already expired by DecMan's \
                 clock, so DecMan asks for a new one every {secs} seconds. Check the clocks of \
                 DecMan and the IdP",
                secs = IDP_RETRY_DELAY.as_secs()
            );
        }
        state.token = Some(CachedToken {
            value: value.clone(),
            refresh_at: fetched_at + refresh_after(expires_in),
            expires_at: fetched_at + lifetime(expires_in),
        });
        Ok(value)
    }

    /// Log who the first token names. The participant accepts a token only
    /// when its `sub` is `adminApi.auth.user` or in `additionalUsers`, and the
    /// IdP decides the `sub`, so the log line tells the operator which user to
    /// add.
    fn log_identity(&self, token: &str) {
        match token_identity(token) {
            Some((sub, aud)) => tracing::info!(
                client_id = %self.config.client_id,
                sub = %sub,
                aud = %aud,
                "Got the first Canton Admin API token. The participant must list this sub in \
                 adminApi.auth.user or adminApi.auth.additionalUsers, and its \
                 adminApi.auth.targetAudience must be among the aud"
            ),
            None => tracing::info!(
                client_id = %self.config.client_id,
                "Got the first Canton Admin API token. It is not a JWT, so DecMan cannot show \
                 its sub"
            ),
        }
    }

    /// The token endpoint, on the scheme, host and port of the discovery URL.
    /// The secret then goes only to the host the operator configured. This
    /// also covers a Keycloak that advertises a public hostname a pod cannot
    /// reach.
    async fn discover_token_endpoint(&self) -> Result<String> {
        let url = &self.config.well_known_url;
        let response = self
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("fetching the OIDC discovery document {url}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("the OIDC discovery document {url} returned HTTP {status}");
        }
        let document: DiscoveryDocument = response
            .json()
            .await
            .with_context(|| format!("{url} is not an OIDC discovery document"))?;
        Ok(rewrite_authority(&document.token_endpoint, url))
    }

    async fn request_token(&self, endpoint: &str) -> Result<TokenResponse> {
        let mut form = vec![
            ("grant_type", "client_credentials"),
            ("client_id", self.config.client_id.as_str()),
            ("client_secret", self.config.client_secret.as_str()),
            ("audience", self.config.audience.as_str()),
        ];
        if let Some(scope) = &self.config.scope {
            form.push(("scope", scope.as_str()));
        }
        let response = self
            .http
            .post(endpoint)
            .form(&form)
            .send()
            .await
            .with_context(|| format!("requesting a token from {endpoint}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "{endpoint} refused client {client_id} with HTTP {status}: {reason}",
                client_id = self.config.client_id,
                reason = self.refusal_reason(&body)
            );
        }
        response
            .json()
            .await
            .with_context(|| format!("{endpoint} returned no access token"))
    }

    /// The IdP's reason for refusing, safe to log. An RFC 6749 error reply
    /// names it in `error` and `error_description`; any other body is kept,
    /// cut short. A server that echoes the request would repeat the secret,
    /// raw, form-encoded or JSON-escaped, so all three forms are cut out first.
    fn refusal_reason(&self, body: &str) -> String {
        let reason = match serde_json::from_str::<OAuthError>(body) {
            Ok(OAuthError {
                error,
                error_description: Some(description),
            }) => format!("{error}: {description}"),
            Ok(OAuthError { error, .. }) => error,
            Err(_) => body.to_string(),
        };
        let secret = self.config.client_secret.as_str();
        let reason = if secret.is_empty() {
            reason
        } else {
            let json_escaped = serde_json::to_string(secret).unwrap_or_default();
            let json_escaped = json_escaped
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(secret);
            reason
                .replace(secret, "<redacted>")
                .replace(&form_encoded(secret), "<redacted>")
                .replace(json_escaped, "<redacted>")
        };
        truncate_for_log(&reason).to_string()
    }
}

/// How long a token that lives `expires_in` seconds stays valid.
fn lifetime(expires_in: Option<u64>) -> Duration {
    expires_in.map_or(UNKNOWN_LIFETIME, |secs| {
        Duration::from_secs(secs).min(MAX_LIFETIME)
    })
}

/// How long to use a token that lives `expires_in` seconds. A token that has
/// already expired is kept for the retry delay, so DecMan does not ask the
/// IdP on every call.
fn refresh_after(expires_in: Option<u64>) -> Duration {
    match expires_in {
        None => UNKNOWN_LIFETIME,
        Some(0) => IDP_RETRY_DELAY,
        Some(_) => {
            let lifetime = lifetime(expires_in);
            lifetime - MAX_REFRESH_MARGIN.min(lifetime / 2)
        }
    }
}

/// `value` as `application/x-www-form-urlencoded` writes it.
fn form_encoded(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                encoded.push(char::from(byte));
            }
            b' ' => encoded.push('+'),
            _ => {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

/// The claims of a JWT, read without checking the signature. DecMan only
/// logs them and times its refresh by them; the participant does the checking.
fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()
}

/// How long a JWT has left: `exp` minus DecMan's clock, or 0 once that has
/// passed. An IdP can hand out a token that it issued long ago, so the time
/// left counts, not the whole span from `iat`. That span still caps the
/// result, so a DecMan clock behind the IdP's never keeps a token past `exp`.
fn jwt_lifetime(token: &str) -> Option<u64> {
    let claims = jwt_claims(token)?;
    let exp = claims.get("exp")?.as_u64()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let left = exp.saturating_sub(now);
    let issued_for = claims
        .get("iat")
        .and_then(serde_json::Value::as_u64)
        .map(|iat| exp.saturating_sub(iat));
    Some(issued_for.map_or(left, |span| left.min(span)))
}

/// The `sub` and `aud` claims of a JWT.
fn token_identity(token: &str) -> Option<(String, String)> {
    let claims = jwt_claims(token)?;
    let sub = claims.get("sub")?.as_str()?.to_string();
    let aud = match claims.get("aud") {
        Some(serde_json::Value::String(aud)) => aud.clone(),
        Some(serde_json::Value::Array(auds)) => auds
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    };
    Some((sub, aud))
}

/// A channel to the participant Admin API that adds the bearer token to every
/// call when the node has Admin API credentials, and adds nothing otherwise.
#[derive(Clone, Debug)]
pub struct AdminChannel {
    channel: Channel,
    auth: Option<Arc<AdminApiAuth>>,
}

impl AdminChannel {
    pub fn new(channel: Channel, auth: Option<Arc<AdminApiAuth>>) -> Self {
        Self { channel, auth }
    }
}

impl Service<http::Request<Body>> for AdminChannel {
    type Response = http::Response<Body>;
    type Error = StdError;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.channel.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        // `poll_ready` reserved capacity on this handle, so the call must run
        // on it. Leave a fresh clone behind for the next call.
        let fresh = self.channel.clone();
        let mut channel = std::mem::replace(&mut self.channel, fresh);
        let auth = self.auth.clone();
        Box::pin(async move {
            if let Some(auth) = auth {
                // tonic finds these Statuses in the error chain and returns
                // them to the caller as is. They are UNAVAILABLE, not
                // UNAUTHENTICATED, because the call never reached Canton: the
                // node health probe must not report the Admin API as answering.
                let token = auth.token().await.map_err(|e| {
                    tonic::Status::unavailable(format!(
                        "could not get a token for the Canton Admin API: {e:#}"
                    ))
                })?;
                let mut value =
                    http::HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| {
                        tonic::Status::unavailable(
                            "the IdP returned an Admin API token that is not a valid header value",
                        )
                    })?;
                // Keeps the token out of HPACK tables and Debug output.
                value.set_sensitive(true);
                request
                    .headers_mut()
                    .insert(http::header::AUTHORIZATION, value);
            }
            channel.call(request).await.map_err(Into::into)
        })
    }
}

/// Credentials whose IdP nothing listens on.
#[cfg(test)]
pub(crate) fn unreachable_idp() -> AdminApiAuthConfig {
    AdminApiAuthConfig {
        well_known_url: "http://127.0.0.1:1/.well-known/openid-configuration".to_string(),
        client_id: "decman-admin".to_string(),
        client_secret: "s3cret-value".to_string(),
        audience: "aud".to_string(),
        scope: None,
    }
}

#[cfg(test)]
mod tests {
    use canton_proto_rs::com::digitalasset::canton::topology::admin::v30::{
        GetIdRequest, identity_initialization_service_client::IdentityInitializationServiceClient,
    };
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_string_contains, header, method, path},
    };

    use super::*;
    use crate::{
        auth::tests::{SharedBuffer, captured},
        config::NodeConfig,
        signing::{
            custody::SoftwareKeys,
            fake_admin_api::{FakeAdminApi, TestNode},
        },
    };

    const REQUIRED: [&str; 4] = [
        "DECPM_CANTON_ADMIN_AUTH_URL",
        "DECPM_CANTON_ADMIN_AUTH_CLIENT_ID",
        "DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET",
        "DECPM_CANTON_ADMIN_AUTH_AUDIENCE",
    ];

    /// Requires the message to name exactly the variables in `missing`.
    fn assert_names_missing(message: &str, missing: &[&str]) {
        for name in REQUIRED {
            assert_eq!(
                message.contains(name),
                missing.contains(&name),
                "{name} wrongly named or left out: {message}"
            );
        }
    }

    fn config(server: &MockServer) -> AdminApiAuthConfig {
        AdminApiAuthConfig {
            well_known_url: format!("{uri}/.well-known/openid-configuration", uri = server.uri()),
            client_id: "decman-admin".to_string(),
            client_secret: "s3cret-value".to_string(),
            audience: "https://participant.example/admin".to_string(),
            scope: None,
        }
    }

    async fn idp() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": server.uri(),
                "token_endpoint": format!("{uri}/token", uri = server.uri()),
            })))
            .mount(&server)
            .await;
        server
    }

    fn token_response(token: &str, expires_in: u64) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": token,
            "token_type": "Bearer",
            "expires_in": expires_in,
        }))
    }

    #[tokio::test]
    async fn sends_the_splice_client_credentials_form() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string_contains("grant_type=client_credentials"))
            .and(body_string_contains("client_id=decman-admin"))
            .and(body_string_contains("client_secret=s3cret-value"))
            .and(body_string_contains(
                "audience=https%3A%2F%2Fparticipant.example%2Fadmin",
            ))
            .and(body_string_contains("scope=daml_ledger_api"))
            .respond_with(token_response("tok-1", 300))
            .expect(1)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(AdminApiAuthConfig {
            scope: Some("daml_ledger_api".to_string()),
            ..config(&server)
        })?;

        assert_eq!(auth.token().await?, "tok-1");
        Ok(())
    }

    #[tokio::test]
    async fn reuses_a_token_until_it_nears_expiry() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("long-lived", 3600))
            .expect(1)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        for _ in 0..3 {
            assert_eq!(auth.token().await?, "long-lived");
        }
        let discoveries = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/.well-known/openid-configuration")
            .count();
        assert_eq!(discoveries, 1, "the token endpoint must be looked up once");
        Ok(())
    }

    #[tokio::test]
    async fn an_expired_token_is_replaced_after_the_retry_delay_not_on_every_call() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("expired", 0))
            .expect(1)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        assert_eq!(auth.token().await?, "expired");
        assert_eq!(auth.token().await?, "expired");

        let refresh_at = auth
            .state
            .lock()
            .await
            .token
            .as_ref()
            .context("a token is cached")?
            .refresh_at;
        let wait = refresh_at.saturating_duration_since(Instant::now());
        assert!(
            wait > IDP_RETRY_DELAY - Duration::from_secs(1) && wait <= IDP_RETRY_DELAY,
            "the next request is due in {wait:?}"
        );
        Ok(())
    }

    fn full_settings() -> AdminApiAuthSettings<'static> {
        AdminApiAuthSettings {
            url: Some("https://idp/.well-known/openid-configuration"),
            client_id: Some("decman-admin"),
            client_secret: Some("s3cret-value"),
            audience: Some("aud"),
            scope: None,
        }
    }

    #[test]
    fn no_settings_means_no_token() -> Result<()> {
        assert!(AdminApiAuthConfig::from_settings(AdminApiAuthSettings::default())?.is_none());
        // A manifest that keeps the variables with empty values is the same.
        let empty = AdminApiAuthSettings {
            url: Some(""),
            client_id: Some(" "),
            client_secret: Some(""),
            audience: Some(""),
            scope: Some(""),
        };
        assert!(AdminApiAuthConfig::from_settings(empty)?.is_none());
        Ok(())
    }

    #[test]
    fn four_settings_make_a_credential() -> Result<()> {
        let config = AdminApiAuthConfig::from_settings(AdminApiAuthSettings {
            scope: Some("admin"),
            ..full_settings()
        })?
        .context("all four are set")?;
        assert_eq!(
            config.well_known_url,
            "https://idp/.well-known/openid-configuration"
        );
        assert_eq!(config.client_id, "decman-admin");
        assert_eq!(config.client_secret, "s3cret-value");
        assert_eq!(config.audience, "aud");
        assert_eq!(config.scope.as_deref(), Some("admin"));
        Ok(())
    }

    #[test]
    fn half_a_credential_names_what_is_missing() {
        let message = AdminApiAuthConfig::from_settings(AdminApiAuthSettings {
            client_secret: None,
            audience: Some(""),
            ..full_settings()
        })
        .map(|_| ())
        .expect_err("two settings are missing")
        .to_string();
        assert_names_missing(
            &message,
            &[
                "DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET",
                "DECPM_CANTON_ADMIN_AUTH_AUDIENCE",
            ],
        );

        // A scope on its own is half a credential too.
        let scope_only = AdminApiAuthConfig::from_settings(AdminApiAuthSettings {
            scope: Some("admin"),
            ..AdminApiAuthSettings::default()
        })
        .map(|_| ())
        .expect_err("only the scope is set")
        .to_string();
        assert_names_missing(&scope_only, &REQUIRED);
    }

    fn jwt(claims: serde_json::Value) -> String {
        format!(
            "{header}.{payload}.sig",
            header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#),
            payload = URL_SAFE_NO_PAD.encode(claims.to_string())
        )
    }

    /// Makes the cached token due, so the next call asks the IdP again.
    async fn make_due(auth: &AdminApiAuth) {
        if let Some(token) = &mut auth.state.lock().await.token {
            token.refresh_at = Instant::now();
        }
    }

    #[test]
    fn reads_the_sub_and_aud_the_participant_checks() {
        let auth0 = jwt(serde_json::json!({
            "sub": "abc123@clients",
            "aud": "https://participant.example/admin",
        }));
        assert_eq!(
            token_identity(&auth0),
            Some((
                "abc123@clients".to_string(),
                "https://participant.example/admin".to_string()
            ))
        );

        let keycloak = jwt(serde_json::json!({
            "sub": "5f0c7d1e-0000-4000-8000-000000000000",
            "aud": ["https://participant.example/admin", "account"],
        }));
        assert_eq!(
            token_identity(&keycloak),
            Some((
                "5f0c7d1e-0000-4000-8000-000000000000".to_string(),
                "https://participant.example/admin, account".to_string()
            ))
        );

        assert_eq!(token_identity("opaque-token"), None);
    }

    #[test]
    fn short_lived_tokens_are_replaced_at_half_their_lifetime() {
        assert_eq!(refresh_after(Some(3600)), Duration::from_secs(3540));
        // 120s is where the 60s margin and half the lifetime meet.
        assert_eq!(refresh_after(Some(121)), Duration::from_secs(61));
        assert_eq!(refresh_after(Some(120)), Duration::from_secs(60));
        assert_eq!(refresh_after(Some(119)), Duration::from_millis(59_500));
        assert_eq!(refresh_after(Some(60)), Duration::from_secs(30));
        assert_eq!(refresh_after(Some(0)), IDP_RETRY_DELAY);
        assert_eq!(refresh_after(None), UNKNOWN_LIFETIME);
    }

    /// A node whose Admin API is `fake`, with `auth` as its credentials.
    async fn node(fake: &FakeAdminApi, auth: Option<AdminApiAuthConfig>) -> Result<TestNode> {
        let mut node = fake.node(SoftwareKeys::Refused, false).await?;
        node.config.canton.admin_api_auth = auth.map(AdminApiAuth::new).transpose()?.map(Arc::new);
        Ok(node)
    }

    async fn get_id(config: &crate::config::NodeConfig) -> std::result::Result<(), tonic::Status> {
        let channel = config
            .admin_channel()
            .await
            .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
        IdentityInitializationServiceClient::new(channel)
            .get_id(GetIdRequest {})
            .await
            .map(drop)
    }

    #[tokio::test]
    async fn every_admin_call_carries_the_bearer_token() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("tok-xyz", 3600))
            .expect(1)
            .mount(&server)
            .await;
        let fake = FakeAdminApi::start(vec![]).await?;
        let node = node(&fake, Some(config(&server))).await?;

        get_id(&node.config).await?;
        // A second channel from a clone of the config shares the token.
        get_id(&node.config.clone()).await?;

        let bearer = Some("Bearer tok-xyz".to_string());
        assert_eq!(fake.authorization_headers(), vec![bearer.clone(), bearer]);
        Ok(())
    }

    #[tokio::test]
    async fn without_credentials_no_header_is_sent() -> Result<()> {
        let fake = FakeAdminApi::start(vec![]).await?;
        let node = node(&fake, None).await?;

        get_id(&node.config).await?;

        assert_eq!(fake.authorization_headers(), vec![None]);
        Ok(())
    }

    #[tokio::test]
    async fn an_unreachable_idp_fails_the_call_before_it_reaches_canton() -> Result<()> {
        let fake = FakeAdminApi::start(vec![]).await?;
        let node = node(&fake, Some(unreachable_idp())).await?;

        let status = get_id(&node.config)
            .await
            .expect_err("no token, so no call");

        assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
        let message = status.message();
        assert!(
            message.contains("http://127.0.0.1:1/.well-known/openid-configuration"),
            "the error does not name the IdP it could not reach: {message}"
        );
        assert!(!message.contains("s3cret-value"), "{message}");
        assert!(fake.authorization_headers().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn leaves_the_scope_out_of_the_form_when_unset() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("tok", 300))
            .expect(1)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        auth.token().await?;

        let requests = server.received_requests().await.unwrap_or_default();
        let form = requests
            .iter()
            .find(|r| r.url.path() == "/token")
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .context("one token request")?;
        assert!(form.contains("audience="), "{form}");
        assert!(!form.contains("scope"), "{form}");
        Ok(())
    }

    #[tokio::test]
    async fn keeps_the_token_request_on_the_discovery_host() -> Result<()> {
        let issuer = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer.uri(),
                "token_endpoint": format!(
                    "{uri}/realms/decman/protocol/openid-connect/token",
                    uri = elsewhere.uri()
                ),
            })))
            .mount(&issuer)
            .await;
        Mock::given(method("POST"))
            .and(path("/realms/decman/protocol/openid-connect/token"))
            .and(body_string_contains("grant_type=client_credentials"))
            .respond_with(token_response("same-host", 300))
            .expect(1)
            .mount(&issuer)
            .await;
        let auth = AdminApiAuth::new(config(&issuer))?;

        assert_eq!(auth.token().await?, "same-host");
        let sent_elsewhere = elsewhere.received_requests().await.unwrap_or_default();
        assert!(sent_elsewhere.is_empty(), "{sent_elsewhere:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() -> Result<()> {
        let server = idp().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{uri}/token", uri = elsewhere.uri())),
            )
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("a redirect")
        );

        assert!(message.contains("307"), "{message}");
        let sent_elsewhere = elsewhere.received_requests().await.unwrap_or_default();
        assert!(sent_elsewhere.is_empty(), "{sent_elsewhere:?}");
        Ok(())
    }

    #[tokio::test]
    async fn an_echoed_form_encoded_secret_is_cut_out() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(|request: &wiremock::Request| {
                ResponseTemplate::new(400).set_body_bytes(request.body.clone())
            })
            .mount(&server)
            .await;
        let secret = "Ab+c/d= x";
        let auth = AdminApiAuth::new(AdminApiAuthConfig {
            client_secret: secret.to_string(),
            ..config(&server)
        })?;

        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("the IdP refused")
        );

        assert!(message.contains("client_id=decman-admin"), "{message}");
        assert!(message.contains("client_secret=<redacted>"), "{message}");
        assert!(!message.contains("Ab%2Bc%2Fd%3D+x"), "{message}");
        assert!(!message.contains(secret), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_current_token_until_it_expires() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("current", 4))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(503))
            .with_priority(2)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;
        let token_requests = || async {
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .filter(|r| r.url.path() == "/token")
                .count()
        };

        assert_eq!(auth.token().await?, "current");
        // The 4s token is due after 2s and expires after 4s.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(auth.token().await?, "current");
        assert_eq!(auth.token().await?, "current");
        assert_eq!(
            token_requests().await,
            2,
            "after a failed refresh, the next call must not ask the IdP again at once"
        );

        tokio::time::sleep(Duration::from_secs(2)).await;
        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("the token expired")
        );
        assert!(message.contains("503"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn a_huge_expires_in_is_capped() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("forever", u64::MAX))
            .expect(1)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        assert_eq!(auth.token().await?, "forever");
        assert_eq!(auth.token().await?, "forever");
        assert_eq!(lifetime(Some(u64::MAX)), MAX_LIFETIME);
        assert_eq!(
            refresh_after(Some(u64::MAX)),
            MAX_LIFETIME - MAX_REFRESH_MARGIN
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_participant_that_wants_a_token_gets_a_startup_hint() -> Result<()> {
        let fake = FakeAdminApi::start(vec![]).await?;
        fake.require_token();
        let mut node = node(&fake, None).await?;
        node.config.node.participant_id = None;

        let message = format!(
            "{error:#}",
            error = crate::utils::resolve_participant_id(&mut node.config)
                .await
                .expect_err("the participant refused the call")
        );

        assert!(message.contains("DECPM_CANTON_ADMIN_AUTH_URL"), "{message}");
        assert!(message.contains("Admin API authentication"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn a_participant_that_wants_a_token_accepts_the_one_decman_sends() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("tok", 3600))
            .mount(&server)
            .await;
        let fake = FakeAdminApi::start(vec![]).await?;
        let mut node = node(&fake, Some(config(&server))).await?;
        node.config.node.participant_id = None;
        fake.require_token();

        crate::utils::resolve_participant_id(&mut node.config).await?;

        assert_eq!(
            fake.authorization_headers(),
            vec![Some("Bearer tok".to_string())]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_new_token_replaces_the_old_one_before_it_expires() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("first", 4))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("second", 4))
            .with_priority(2)
            .expect(1)
            .mount(&server)
            .await;
        let fake = FakeAdminApi::start(vec![]).await?;
        let node = node(&fake, Some(config(&server))).await?;

        get_id(&node.config).await?;
        get_id(&node.config).await?;
        // The 4s token is due after 2s, before it expires.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        get_id(&node.config).await?;

        let bearer = |token: &str| Some(format!("Bearer {token}"));
        assert_eq!(
            fake.authorization_headers(),
            vec![bearer("first"), bearer("first"), bearer("second")]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_non_jwt_token_without_expires_in_is_reused() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "no-expiry",
                "token_type": "Bearer",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        assert_eq!(auth.token().await?, "no-expiry");
        assert_eq!(auth.token().await?, "no-expiry");
        Ok(())
    }

    #[test]
    fn a_jwt_lives_until_its_exp_by_decmans_clock_and_never_past_exp_minus_iat() -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let lifetime = |claims| jwt_lifetime(&jwt(claims));

        let expired = lifetime(serde_json::json!({ "iat": now - 3601, "exp": now - 1 }));
        assert_eq!(expired, Some(0));
        let no_iat = lifetime(serde_json::json!({ "exp": now + 600 }));
        assert!(
            no_iat.is_some_and(|secs| (599..=600).contains(&secs)),
            "{no_iat:?}"
        );
        // Issued an hour ago, so 10s are left of its 3600s.
        let aged = lifetime(serde_json::json!({ "iat": now - 3590, "exp": now + 10 }));
        assert!(
            aged.is_some_and(|secs| (9..=10).contains(&secs)),
            "{aged:?}"
        );
        // DecMan's clock is 1000s behind the IdP's. The token still lives only 4s.
        let clock_behind = lifetime(serde_json::json!({ "iat": now + 1000, "exp": now + 1004 }));
        assert_eq!(clock_behind, Some(4));
        let not_a_number = lifetime(serde_json::json!({ "exp": "soon" }));
        assert_eq!(not_a_number, None);
        Ok(())
    }

    #[tokio::test]
    async fn an_aged_jwt_without_expires_in_is_kept_only_for_the_time_it_has_left() -> Result<()> {
        let server = idp().await;
        // The IdP issued this token an hour ago. It has 4s left, so it is due
        // after 2s, not after most of an hour.
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let aged = jwt(serde_json::json!({ "iat": now - 3596, "exp": now + 4 }));
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": aged,
                "token_type": "Bearer",
            })))
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;
        let token_requests = || async {
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .filter(|r| r.url.path() == "/token")
                .count()
        };

        auth.token().await?;
        auth.token().await?;
        assert_eq!(
            token_requests().await,
            1,
            "the token with 4s left was not reused"
        );
        tokio::time::sleep(Duration::from_millis(2500)).await;
        auth.token().await?;
        assert_eq!(
            token_requests().await,
            2,
            "the token with 4s left was kept past 2s"
        );
        Ok(())
    }

    #[test]
    fn a_trailing_line_break_is_dropped_but_spaces_are_kept() -> Result<()> {
        let config = AdminApiAuthConfig::from_settings(AdminApiAuthSettings {
            client_id: Some("decman-admin\n"),
            client_secret: Some(" s3cret with spaces \r\n"),
            ..full_settings()
        })?
        .context("all four are set")?;
        assert_eq!(config.client_id, "decman-admin");
        assert_eq!(config.client_secret, " s3cret with spaces ");
        Ok(())
    }

    #[tokio::test]
    async fn a_json_escaped_secret_in_a_refusal_is_cut_out() -> Result<()> {
        let server = idp().await;
        let secret = r#"s3"cret\value"#;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "echo": { "client_id": "decman-admin", "client_secret": secret },
            })))
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(AdminApiAuthConfig {
            client_secret: secret.to_string(),
            ..config(&server)
        })?;

        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("the IdP refused")
        );

        assert!(
            message.contains(r#""client_secret":"<redacted>""#),
            "{message}"
        );
        assert!(!message.contains(r#"s3\"cret\\value"#), "{message}");
        assert!(!message.contains(secret), "{message}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_calls_wait_for_one_token_request() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("shared", 3600).set_delay(Duration::from_millis(300)))
            .expect(1)
            .mount(&server)
            .await;
        let fake = FakeAdminApi::start(vec![]).await?;
        let node = node(&fake, Some(config(&server))).await?;
        let channel = node.config.admin_channel().await?;

        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let mut client = IdentityInitializationServiceClient::new(channel.clone());
            calls.spawn(async move { client.get_id(GetIdRequest {}).await.map(drop) });
        }
        while let Some(call) = calls.join_next().await {
            call??;
        }

        assert_eq!(
            fake.authorization_headers(),
            vec![Some("Bearer shared".to_string()); 8]
        );
        Ok(())
    }

    #[tokio::test]
    async fn sequential_calls_on_one_client_all_carry_the_token() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("tok-seq", 3600))
            .expect(1)
            .mount(&server)
            .await;
        let fake = FakeAdminApi::start(vec![]).await?;
        let node = node(&fake, Some(config(&server))).await?;
        let mut client =
            IdentityInitializationServiceClient::new(node.config.admin_channel().await?);

        for _ in 0..3 {
            client.get_id(GetIdRequest {}).await?;
        }

        assert_eq!(
            fake.authorization_headers(),
            vec![Some("Bearer tok-seq".to_string()); 3]
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_startup_participant_id_lookup_carries_the_token() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("startup", 3600))
            .expect(1)
            .mount(&server)
            .await;
        let fake = FakeAdminApi::start(vec![]).await?;
        let mut node = node(&fake, Some(config(&server))).await?;
        let expected = node.config.participant_id().to_string();
        node.config.node.participant_id = None;

        crate::utils::resolve_participant_id(&mut node.config).await?;

        assert_eq!(node.config.participant_id().to_string(), expected);
        assert_eq!(
            fake.authorization_headers(),
            vec![Some("Bearer startup".to_string())]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_client_fails_the_admin_call_until_the_idp_accepts_it() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": "invalid_client",
                "error_description": "Invalid client or Invalid client credentials",
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response("after-fix", 3600))
            .with_priority(2)
            .mount(&server)
            .await;
        let fake = FakeAdminApi::start(vec![]).await?;
        let node = node(&fake, Some(config(&server))).await?;

        let status = get_id(&node.config)
            .await
            .expect_err("the IdP refused the client");
        assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
        assert!(status.message().contains("invalid_client"), "{status:?}");
        assert!(status.message().contains("decman-admin"), "{status:?}");
        assert!(!status.message().contains("s3cret-value"), "{status:?}");
        assert!(fake.authorization_headers().is_empty());

        get_id(&node.config).await?;
        assert_eq!(
            fake.authorization_headers(),
            vec![Some("Bearer after-fix".to_string())]
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_idp_reply_that_echoes_the_secret_does_not_leak_it() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                "bad request: grant_type=client_credentials&client_id=decman-admin\
                 &client_secret=s3cret-value&audience=aud",
            ))
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("the IdP refused")
        );

        assert!(
            message.contains("400") && message.contains("client_id=decman-admin"),
            "the error lost the IdP's reply: {message}"
        );
        assert!(!message.contains("s3cret-value"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn a_broken_discovery_document_names_the_url_and_the_problem() -> Result<()> {
        let missing = MockServer::start().await;
        let auth = AdminApiAuth::new(config(&missing))?;
        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("no discovery")
        );
        assert!(
            message.contains(&format!(
                "{uri}/.well-known/openid-configuration",
                uri = missing.uri()
            )) && message.contains("404"),
            "{message}"
        );

        let not_oidc = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": not_oidc.uri(),
            })))
            .mount(&not_oidc)
            .await;
        let auth = AdminApiAuth::new(config(&not_oidc))?;
        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("no token_endpoint")
        );
        assert!(
            message.contains("is not an OIDC discovery document"),
            "{message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_token_reply_without_an_access_token_is_an_error() -> Result<()> {
        let server = idp().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "token_type": "Bearer",
                "expires_in": 300,
            })))
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        let message = format!(
            "{error:#}",
            error = auth.token().await.expect_err("no access_token")
        );

        assert!(message.contains("returned no access token"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn logs_the_sub_and_aud_of_the_first_token_only_and_never_the_secret() -> Result<()> {
        let server = idp().await;
        let token = jwt(serde_json::json!({
            "sub": "decman-admin@clients",
            "aud": "https://participant.example/admin",
        }));
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(token_response(&token, 3600))
            .expect(2)
            .mount(&server)
            .await;
        let auth = AdminApiAuth::new(config(&server))?;

        let buffer = SharedBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .with_env_filter("dec_party_manager=trace")
            .finish();
        {
            let _guard = tracing::subscriber::set_default(subscriber);
            auth.token().await?;
            make_due(&auth).await;
            auth.token().await?;
        }

        let logs = captured(&buffer)?;
        let identity: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("sub=decman-admin@clients"))
            .collect();
        assert_eq!(identity.len(), 1, "{logs}");
        assert!(
            identity[0].contains("aud=https://participant.example/admin"),
            "{logs}"
        );
        assert!(!logs.contains("s3cret-value"), "{logs}");
        Ok(())
    }

    #[tokio::test]
    async fn the_node_config_hides_the_secret() -> Result<()> {
        let server = idp().await;
        let mut node_config = NodeConfig::default();
        node_config.canton.admin_api_auth = Some(Arc::new(AdminApiAuth::new(config(&server))?));

        let debug = format!("{node_config:?}");
        assert!(debug.contains("decman-admin"), "{debug}");
        assert!(!debug.contains("s3cret-value"), "{debug}");
        let json = serde_json::to_string(&node_config)?;
        assert!(!json.contains("s3cret-value"), "{json}");
        Ok(())
    }
}
