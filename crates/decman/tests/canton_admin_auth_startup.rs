//! Startup with the `DECPM_CANTON_ADMIN_AUTH_*` variables, run against the
//! real binary. The binary reads the variables through clap, so these tests
//! cover the names an operator sets, not only the checks behind them.
//!
//! Every case here stops during startup. A child that is still running after
//! [`STARTUP_LIMIT`] is killed and fails its test.

use std::{
    convert::Infallible,
    net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener},
    process::Output,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use hyper::{
    Body, Response, Server,
    server::conn::AddrIncoming,
    service::{make_service_fn, service_fn},
};
use tokio::process::Command;

const URL: &str = "DECPM_CANTON_ADMIN_AUTH_URL";
const CLIENT_ID: &str = "DECPM_CANTON_ADMIN_AUTH_CLIENT_ID";
const CLIENT_SECRET: &str = "DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET";
const AUDIENCE: &str = "DECPM_CANTON_ADMIN_AUTH_AUDIENCE";
const SCOPE: &str = "DECPM_CANTON_ADMIN_AUTH_SCOPE";
const REQUIRED: [&str; 4] = [URL, CLIENT_ID, CLIENT_SECRET, AUDIENCE];

const SECRET: &str = "startup-test-secret";
/// Nothing listens on port 1, so the IdP cannot be reached.
const UNREACHABLE_IDP: &str = "http://127.0.0.1:1/.well-known/openid-configuration";
const STARTUP_LIMIT: Duration = Duration::from_secs(30);

fn value(name: &str) -> &'static str {
    match name {
        URL => UNREACHABLE_IDP,
        CLIENT_SECRET => SECRET,
        _ => "decman-startup-test",
    }
}

/// A loopback port that nothing listens on.
fn closed_port() -> Result<u16> {
    let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

/// Run `serve` with `auth` as its only `DECPM_*` settings besides the Admin
/// API address, and return what it printed.
async fn serve(auth: &[(&str, &str)], admin_port: u16) -> Result<(Output, String)> {
    let dir = tempfile::tempdir()?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_dec-party-manager"));
    command.arg("--dir").arg(dir.path()).arg("serve");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("DECPM_") {
            command.env_remove(key);
        }
    }
    command
        .env("RUST_LOG", "dec_party_manager=trace")
        .env("DECPM_CANTON_ADMIN_HOST", "127.0.0.1")
        .env("DECPM_CANTON_ADMIN_PORT", admin_port.to_string())
        .envs(auth.iter().copied())
        .kill_on_drop(true);
    let output = tokio::time::timeout(STARTUP_LIMIT, command.output())
        .await
        .context("DecMan kept running instead of stopping during startup")??;
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((output, printed))
}

#[tokio::test]
async fn a_partial_credential_stops_startup_and_names_what_is_missing() -> Result<()> {
    let admin_port = closed_port()?;
    let mut cases: Vec<Vec<(&str, &str)>> = [URL, CLIENT_ID, CLIENT_SECRET, AUDIENCE, SCOPE]
        .into_iter()
        .map(|name| vec![(name, value(name))])
        .collect();
    cases.push(vec![
        (URL, value(URL)),
        (CLIENT_ID, value(CLIENT_ID)),
        (CLIENT_SECRET, value(CLIENT_SECRET)),
        (AUDIENCE, ""),
    ]);

    for auth in cases {
        let (output, printed) = serve(&auth, admin_port).await?;

        assert!(!output.status.success(), "{auth:?} started: {printed}");
        assert!(printed.contains("half configured"), "{auth:?}: {printed}");
        for name in REQUIRED {
            let missing = !auth
                .iter()
                .any(|(set, value)| *set == name && !value.is_empty());
            assert_eq!(
                printed.contains(name),
                missing,
                "{auth:?}: {name} wrongly named or left out: {printed}"
            );
        }
        assert!(!printed.contains(SECRET), "{auth:?}: {printed}");
    }
    Ok(())
}

#[tokio::test]
async fn empty_variables_start_without_a_token() -> Result<()> {
    let admin_port = closed_port()?;
    let auth: Vec<(&str, &str)> = [URL, CLIENT_ID, CLIENT_SECRET, AUDIENCE, SCOPE]
        .into_iter()
        .map(|name| (name, ""))
        .collect();

    let (output, printed) = serve(&auth, admin_port).await?;

    // Startup gets past the settings and stops at the participant-id lookup,
    // because nothing serves the Admin API.
    assert!(!output.status.success(), "{printed}");
    assert!(
        printed.contains(&format!("127.0.0.1:{admin_port}")),
        "startup did not reach the Admin API: {printed}"
    );
    assert!(!printed.contains("half configured"), "{printed}");
    assert!(
        !printed.contains("Canton Admin API calls carry a token")
            && !printed.contains("could not get a token"),
        "{printed}"
    );
    Ok(())
}

#[tokio::test]
async fn an_unreachable_idp_stops_startup_before_any_admin_call() -> Result<()> {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .context("binding the stand-in Admin API")?;
    let admin_port = listener.local_addr()?.port();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let make_service = make_service_fn(move |_| {
        let counted = counted.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |_request| {
                counted.fetch_add(1, Ordering::SeqCst);
                async { Ok::<_, Infallible>(Response::new(Body::empty())) }
            }))
        }
    });
    let admin_api = tokio::spawn(
        Server::builder(AddrIncoming::from_listener(listener)?)
            .http2_only(true)
            .serve(make_service),
    );
    let auth: Vec<(&str, &str)> = REQUIRED.into_iter().map(|n| (n, value(n))).collect();

    let (output, printed) = serve(&auth, admin_port).await?;
    admin_api.abort();

    assert!(!output.status.success(), "{printed}");
    assert!(
        printed.contains("could not get a token for the Canton Admin API")
            && printed.contains(UNREACHABLE_IDP),
        "the startup error does not name the IdP failure: {printed}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "an Admin API call went out without a token"
    );
    assert!(!printed.contains(SECRET), "{printed}");
    Ok(())
}
