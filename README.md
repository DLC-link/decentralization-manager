# Canton Decentralized Party Manager

A web application for managing decentralized parties in Canton blockchain networks. Provides a user interface for onboarding new parties, deploying governance contracts, and managing participant membership.

## How it works

Decentralization Manager lets several organizations control one Canton party together. This party is the Decentralized Party. The Daml code calls it `governanceParty`. Each organization runs a participant node. The participant nodes host the Decentralized Party and own its namespace. Enough of these namespace owners to meet the namespace threshold must sign each topology change. For example, a topology change adds or removes a host.

The organizations act through member parties. `GovernanceRules.members` lists the member parties, and each one is a normal Canton party. Member parties propose governed actions and confirm them through a `GovernanceRules` contract. The Decentralized Party is the signatory of that contract. When enough member parties confirm an action, one of them executes it. The action then runs with the authority of the Decentralized Party and of the proposer.

The [Threshold Model](docs/ARCHITECTURE.md#threshold-model) lists the party's three thresholds and what each one counts.

## Features

- **Web-Based Management UI**: React frontend for managing decentralized parties
- **Multi-Party Onboarding**: Coordinated workflow for creating decentralized party namespaces
- **Contract Deployment**: Upload DAR files and deploy governance contracts with multi-party signing
- **Governance Actions**: View and manage governance confirmations with threshold-based execution
- **Participant Management**: View party membership and kick participants. A kick is a topology change, and enough namespace owners to meet the namespace threshold sign it. A kick is not a governance vote. It leaves the organization's member party in `GovernanceRules`. A **Remove Governance Member** vote removes that party
- **OAuth Authentication (Keycloak or Auth0)**: Supports M2M (client_credentials) and password flows for Ledger API access; per-node choice of provider for both frontend gating and outbound Canton tokens
- **Secure P2P Communication**: Noise Protocol Framework for encrypted coordinator-peer communication
- **Real-time Status**: Live peer connectivity monitoring and workflow progress tracking
- **Canton Integration**: Native gRPC integration with Canton Admin and Ledger APIs

## Documentation

- [Public documentation](https://docs.bitsafe.finance/decentralization-manager) -- The Decentralization Manager guides on docs.bitsafe.finance
- [Architecture Overview](docs/ARCHITECTURE.md) -- System architecture, core concepts, communication protocol, and technical constraints
- [User Guide](USER_GUIDE.md) -- Running a single node with Docker: images, ports, and the main settings
- [Adding a Member to a Decentralized Party](docs/ADDING_A_MEMBER_TO_A_DECENTRALIZED_PARTY.md) -- Running the add-party workflow: prerequisites, downtime, and recovery
- [Decentralizing an External Party](docs/DECENTRALIZING_AN_EXTERNAL_PARTY.md) -- Hosting a wallet-held party on several participants with the tenant API
- [Decentralizing an Existing Party](docs/DECENTRALIZING_AN_EXISTING_PARTY.md) -- Adding hosts to a local party for failover or co-validation
- [Purging a Former Party](docs/PURGING_A_FORMER_PARTY.md) -- Deleting the stale contracts a participant keeps after it leaves a party, and recovering from a failed purge
- [Custom Daml Templates](docs/CUSTOM_DAML_TEMPLATES.md) -- Authoring and deploying your own Daml governance templates
- [DecMan dApp](docs/dapp/README.md) -- Self-hosting, developing and operating the browser dApp, and vetting its package
- [Deployment Guide](docs/DEPLOYMENT_GUIDE.md) -- Deploying a node to Kubernetes from scratch: manifests, identity-provider setup, and configuration reference
- [Use Cases](docs/USE_CASES.md) -- Joint custody governance, FAR rewards, multi-sig wallet, and utility service walkthroughs
- [Contributing Guide](docs/CONTRIBUTING.md) -- Development setup, coding standards, commit conventions, and the PR process

### Reading these docs with an AI assistant

The public docs serve every page as plain Markdown for AI assistants and other tools:

- [`llms.txt`](https://docs.bitsafe.finance/llms.txt) lists every page with a link to its Markdown copy.
- If you add `.md` to a page URL, the site returns that page as Markdown. An example is <https://docs.bitsafe.finance/decentralization-manager.md>.
- [`llms-full.txt`](https://docs.bitsafe.finance/llms-full.txt) holds every page in one file. It covers every BitSafe product, so it is large.

To learn the concepts from this repository, give the assistant these files in this order:

1. This README.
2. The [Core Concepts](https://github.com/DLC-link/decentralization-manager/blob/main/docs/ARCHITECTURE.md#core-concepts) and [Governance System](https://github.com/DLC-link/decentralization-manager/blob/main/docs/ARCHITECTURE.md#governance-system) sections of `docs/ARCHITECTURE.md`.
3. [`docs/CUSTOM_DAML_TEMPLATES.md`](https://github.com/DLC-link/decentralization-manager/blob/main/docs/CUSTOM_DAML_TEMPLATES.md), if you write your own governed actions.
4. The Daml source of the governance engine: [`Rules.daml`](https://github.com/DLC-link/decentralization-manager/blob/main/daml/governance-core/daml/Governance/Rules.daml) and [`Action.daml`](https://github.com/DLC-link/decentralization-manager/blob/main/daml/governance-action-v1/daml/Governance/Action.daml).

## Architecture

The application runs as an HTTP server with an embedded React frontend. Multiple instances coordinate via the Noise Protocol:

- **Coordinator**: Initiates workflows and orchestrates multi-party operations
- **Peers**: Respond to coordinator commands, sign proposals, and execute local operations
- **Automatic Key Management**: Noise keypairs are generated automatically on first run

```
┌─────────────────┐     Noise Protocol      ┌─────────────────┐
│  Participant 1  │◄───────────────────────►│  Participant 2  │
│   (Coordinator) │                         │     (Peer)      │
│   HTTP :8081    │                         │   HTTP :8082    │
│   Noise :9001   │                         │   Noise :9002   │
└────────┬────────┘                         └────────┬────────┘
         │                                           │
         │              Canton Network               │
         └───────────────────┬───────────────────────┘
                             │
                    ┌────────▼────────┐
                    │  Canton Nodes   │
                    │  (Admin/Ledger  │
                    │      APIs)      │
                    └─────────────────┘
```

## Quick Start

### Prerequisites

- Rust toolchain (for building from source)
- Access to Canton participant nodes (Admin API and Ledger API)
- Docker (optional, for containerized deployment). Building the image also
  requires an SSH key registered on a GitHub account — see
  [Running with Docker](#running-with-docker)

### Running Locally

```bash
# Build and run with env vars
DECPM_DIR=./development/participant-1 \
DECPM_PORT=8081 \
DECPM_CANTON_ADMIN_HOST=localhost \
DECPM_CANTON_ADMIN_PORT=5002 \
DECPM_CANTON_LEDGER_HOST=localhost \
DECPM_CANTON_LEDGER_PORT=5001 \
DECPM_NOISE_PORT=9001 \
cargo run -p decman -- serve

# Or with a .env file in the data directory
cargo run -p decman -- -d ./development/participant-1 serve

# Or with release build
cargo build --release -p decman
DECPM_PORT=8081 ./target/release/dec-party-manager -d ./development/participant-1 serve
```

Open http://localhost:8081 in your browser.

### Running with Docker

> **An SSH key is required to build the image.** The build compiles the
> `canton-lib` Rust dependency, which Cargo fetches from GitHub over SSH, so
> BuildKit needs an SSH key forwarded into the build via `--ssh`. `canton-lib`
> is a **public** repository, so any SSH key registered on any GitHub account
> works — no special repository access is required. Point `--ssh default=` at
> your private key file, or pass just `--ssh default` to forward your running
> `ssh-agent`.

```bash
# Build the image (forward an SSH key registered on a GitHub account;
# replace the key path with your own)
docker build --ssh default=$HOME/.ssh/id_ed25519 -f development/Dockerfile -t dec-party-manager .

# Run a single instance
docker run -p 8080:8080 -v ./data:/data \
  -e DECPM_CANTON_ADMIN_HOST=canton-node \
  -e DECPM_CANTON_ADMIN_PORT=5002 \
  -e DECPM_CANTON_LEDGER_HOST=canton-node \
  -e DECPM_CANTON_LEDGER_PORT=5001 \
  -e DECPM_NOISE_PORT=9001 \
  -e DECPM_CANTON_SYNCHRONIZER=global \
  -e DECPM_CANTON_NETWORK=devnet \
  dec-party-manager
```

Published releases ship that same binary as two images, `…:<tag>` and
`…:<tag>-nonroot`; the second runs as uid 65532 and defaults `DECPM_DIR` to
`/home/nonroot`, so its mount goes at `/home/nonroot/data` and the host
directory has to belong to that uid. The `chown` is recursive because a `./data`
left behind by the root image holds root-owned files — the SQLite database and
the mode-0600 Noise key — that uid 65532 could otherwise not open:

```bash
mkdir -p ./data && sudo chown -R 65532:65532 ./data
docker run -p 8080:8080 -v ./data:/home/nonroot/data \
  ... public.ecr.aws/dlc-link/decentralization-manager:<tag>-nonroot
```

### Running Multiple Participants (Development)

The Compose services build from `development/Dockerfile` and forward your
`ssh-agent` (`ssh: default`), so add your GitHub-registered SSH key to the
agent before bringing them up:

```bash
ssh-add ~/.ssh/id_ed25519   # your GitHub-registered key
cd development
docker compose up
```

This starts three participant instances on ports 8081, 8082, and 8083.

The compose stack uses bridge networking and reaches Canton through `host.docker.internal`, so it runs the same on Docker Desktop, OrbStack, and Linux. Each participant expects its Canton Ledger/Admin APIs reachable on the host (the standard layout forwards them to `localhost:5001/5002`, `5011/5012`, `5021/5022` — e.g. via `just port-forward`). See the header of [`development/docker-compose.yml`](development/docker-compose.yml) for the full prerequisites.

## Configuration

All node configuration is done via environment variables (prefixed `DECPM_*`) or CLI arguments. The `--dir` (`-d`) flag points to a directory for persistent data. If a `.env` file exists in that directory, it is loaded automatically before parsing CLI arguments.

### Directory Structure

```
participant-dir/
├── .env               # Optional environment file (loaded automatically)
└── data/
    ├── noise.key      # Auto-generated Noise keypair
    ├── decpm.db       # SQLite database (peers, party credentials)
    └── dars/          # DAR files for contract deployment
```

The database file path can be overridden with the `--db` CLI flag.

### Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `DECPM_DIR` | Root directory for persistent data (`--dir`/`-d`) | `.` |
| `DECPM_HOST` | Host address to bind the HTTP/UI server to | `0.0.0.0` |
| `DECPM_PORT` | Port for the HTTP/UI server | `8080` |
| `DECPM_HTTP_KEEP_ALIVE_SECS` | HTTP idle connection timeout in seconds (`0` disables keep-alive); set above the proxy upstream idle timeout | `75` |
| `DECPM_METRICS_PORT` | Port serving Prometheus metrics at `/metrics`, separate from the HTTP/UI port (`0` disables it) | `9464` |
| `DECPM_DB_PATH` | SQLite database path override (CLI flag `--db`) | _(defaults to `{dir}/data/decpm.db`)_ |
| `DECPM_DB_ENCRYPTION_KEY` | Encryption key for secrets stored in the database | _(none)_ |
| `DECPM_KEY_STORE_KEY_FILE` | File with the key that encrypts DecMan's copies of party Daml keys, as 64 hex characters or the base64 of 32 bytes. When unset, DecMan derives the key from a `DECPM_DB_ENCRYPTION_KEY` of at least 32 characters. See [docs/KMS_SIGNING.md](docs/KMS_SIGNING.md) | _(none)_ |
| `DECPM_ALLOW_SOFTWARE_PARTY_KEYS` | Lets DecMan create party keys on a participant without KMS. DecMan then generates each new Daml key itself and keeps it in its key store, so Canton never has to export it. See [docs/KMS_SIGNING.md](docs/KMS_SIGNING.md) | `false` |
| `DECPM_ADMIN_ROLE` | Role name that gates sensitive endpoints (unset skips the role check) | _(none)_ |
| `DECPM_ALLOWED_ORIGIN` | Origin permitted by CORS (e.g. `https://decman.example.com`) | _(none, same-origin only)_ |
| `DECPM_LOG_FORMAT` | Log format. `text` gives the readable console format for local work; any other value gives one JSON object per line | `json` |
| `DECPM_LISTEN_ADDRESS` | Address to listen on for Noise protocol connections | `0.0.0.0` |
| `DECPM_NOISE_PORT` | Port for Noise protocol connections | `9000` |
| `DECPM_PUBLIC_ADDRESS` | Public address that peers use to connect to this node | _(falls back to listen address)_ |
| `DECPM_CANTON_ADMIN_HOST` | Canton Admin API host | `127.0.0.1` |
| `DECPM_CANTON_ADMIN_PORT` | Canton Admin API port | `5002` |
| `DECPM_CANTON_LEDGER_HOST` | Canton Ledger API host | `127.0.0.1` |
| `DECPM_CANTON_LEDGER_PORT` | Canton Ledger API port | `5001` |
| `DECPM_CANTON_SYNCHRONIZER` | Canton synchronizer name | `global` |
| `DECPM_CANTON_NETWORK` | Canton network environment (`devnet`, `testnet`, `mainnet`) | `devnet` |
| `DECPM_SCAN_URL` | Base URL of a Splice scan API of that network, up to and including `/api/scan`. A paid credential accept reads its open mining round from it. A Canton Coin transfer proposal reads its factory and its choice context from it. Unset turns both off | _(none)_ |
| `DECPM_CANTON_ADMIN_TLS` | Speak TLS to the Canton Admin API (see [TLS to the participant](#tls-to-the-participant)) | `false` |
| `DECPM_CANTON_ADMIN_TLS_CA_CERT` | PEM of the CA that issued the Admin API certificate. Needed when that CA is private | _(platform trust store)_ |
| `DECPM_CANTON_ADMIN_TLS_CLIENT_CERT` | PEM client certificate, for an Admin API that requires mTLS | _(none)_ |
| `DECPM_CANTON_ADMIN_TLS_CLIENT_KEY` | PEM client key matching `DECPM_CANTON_ADMIN_TLS_CLIENT_CERT` | _(none)_ |
| `DECPM_CANTON_ADMIN_TLS_DOMAIN` | Name to validate the Admin API certificate against, when it differs from the host being dialed | _(the configured host)_ |
| `DECPM_CANTON_ADMIN_AUTH_URL` | OIDC discovery URL of the IdP that issues Admin API tokens, `<authority>/.well-known/openid-configuration` (see [Admin API authentication](#admin-api-authentication)) | _(none: no token)_ |
| `DECPM_CANTON_ADMIN_AUTH_CLIENT_ID` | OAuth2 client that DecMan logs in as for the Admin API | _(none)_ |
| `DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET` | Secret of that client | _(none)_ |
| `DECPM_CANTON_ADMIN_AUTH_AUDIENCE` | Token audience. Must match the participant's `adminApi.auth.targetAudience` | _(none)_ |
| `DECPM_CANTON_ADMIN_AUTH_SCOPE` | Space-separated scopes, for an IdP that needs them | _(none)_ |
| `DECPM_CANTON_LEDGER_TLS` | Speak TLS to the Canton Ledger API | `false` |
| `DECPM_CANTON_LEDGER_TLS_CA_CERT` | Ledger API equivalent of `DECPM_CANTON_ADMIN_TLS_CA_CERT` | _(platform trust store)_ |
| `DECPM_CANTON_LEDGER_TLS_CLIENT_CERT` | Ledger API equivalent of `DECPM_CANTON_ADMIN_TLS_CLIENT_CERT` | _(none)_ |
| `DECPM_CANTON_LEDGER_TLS_CLIENT_KEY` | Ledger API equivalent of `DECPM_CANTON_ADMIN_TLS_CLIENT_KEY` | _(none)_ |
| `DECPM_CANTON_LEDGER_TLS_DOMAIN` | Ledger API equivalent of `DECPM_CANTON_ADMIN_TLS_DOMAIN` | _(the configured host)_ |
| `DECPM_KEYCLOAK_URL` | Keycloak server URL for frontend auth | _(none)_ |
| `DECPM_KEYCLOAK_REALM` | Keycloak realm name for frontend auth | _(none)_ |
| `DECPM_KEYCLOAK_CLIENT_ID` | Keycloak client ID for frontend auth | _(none)_ |
| `DECPM_KEYCLOAK_INTERNAL_URL` | Internal/backchannel Keycloak URL the server uses for OIDC discovery, JWKS, and introspection when it cannot reach `DECPM_KEYCLOAK_URL` directly (e.g. that is a tailnet host but the pod is in-cluster) | `DECPM_KEYCLOAK_URL` |
| `DECPM_AUTH0_DOMAIN` | Auth0 tenant domain for frontend auth (mutually exclusive with `DECPM_KEYCLOAK_*`) | _(none)_ |
| `DECPM_AUTH0_CLIENT_ID` | Auth0 SPA client ID for frontend auth | _(none)_ |
| `DECPM_AUTH0_AUDIENCE` | Auth0 API audience the SPA's access tokens target | _(none)_ |
| `DECPM_AUTH0_SCOPE` | Extra space-separated scopes the SPA requests. Needed only when the admin role arrives as an Auth0 RBAC scope | _(none)_ |
| `DECPM_JWT_ROLE_CLAIM` | JWT claim that holds an array of role names. Needed only when the IdP puts roles in a namespaced custom claim | _(none)_ |
| `DECPM_TENANT_API_KEYS` | Comma-separated bearer keys for the tenant API (`/v0/tenant/*`). The tenant API is off when this and `DECPM_OPERATOR_API_KEYS` are both unset, except in insecure mode | _(none)_ |
| `DECPM_OPERATOR_API_KEYS` | Comma-separated bearer keys for this node's own operator on the tenant API. Only these keys may act on a party in this node's own namespace. They also work on every other tenant call. Never give one to a wallet provider | _(none)_ |
| `DECPM_TENANT_RATE_LIMIT_PER_MINUTE` | Calls per minute that one tenant API key may make. A call past the limit gets a 429. The ACS block read does not count. An ACS block import counts only when it opens a copy, or when no open copy takes it. `0` turns the limit off. Insecure mode has no limit | `120` |
| `DECPM_VALIDATOR_OPERATOR_PARTY` | This node's Splice validator operator party. An unhost archives the Splice contracts this party holds for the external party that the node leaves. The party also needs a [party credential](#party-credentials-for-the-validator-operator). Unset means an unhost must send `"splice_cleanup": false` | _(none)_ |
| `DECPM_INSECURE` | Run without an IdP: accept any inbound token and present an unsafe HS256 token to Canton (CLI flag `--insecure`). **Never use in production.** See [Insecure mode](#insecure-mode-local-development-without-an-idp) | `false` |
| `DECPM_CANTON_HMAC_SECRET` | HS256 secret decman signs the unsafe Canton token with, in insecure mode. Must match Canton's unsafe auth-service secret | `unsafe` |
| `DECPM_CANTON_HMAC_AUDIENCE` | `aud` claim for the unsafe Canton token, in insecure mode. Must match Canton's `target-audience` | `https://canton.network.global` |
| `DECPM_CANTON_HMAC_SUBJECT` | `sub` claim / ledger user for the unsafe Canton token, in insecure mode | `ledger-api-user` |
| `DECPM_TIMEOUT_HANDSHAKE` | Noise handshake timeout in seconds | `30` |
| `DECPM_TIMEOUT_MESSAGE` | Noise message timeout in seconds | `120` |
| `DECPM_TIMEOUT_RETRY_ATTEMPTS` | Connection retry attempts | `3` |
| `DECPM_TIMEOUT_RETRY_DELAY` | Connection retry delay in seconds | `5` |
| `DECPM_NOISE_RETRY_TIMEOUT_SEC` | Per-attempt timeout for the bounded peer-Noise retry wrapper, in seconds | `5` |
| `DECPM_NOISE_RETRY_MAX_ATTEMPTS` | Total attempts (initial + retries) for the bounded peer-Noise retry wrapper | `2` |
| `DECPM_NOISE_RETRY_BACKOFF_MS` | Backoff between attempts of the bounded peer-Noise retry wrapper, in milliseconds | `250` |
| `DECPM_REWARD_AUTOMATION_INTERVAL_SECS` | How often the CIP-104 reward automation sweeps each decparty for unassigned coupons, in seconds. Enablement is on-ledger, so this sets cadence only | `300` |
| `DECPM_REWARD_EXPIRY_READ_INTERVAL_SECS` | How often the automation re-reads the backlog purely to refresh `decman_reward_oldest_unassigned_expires_in_seconds`, in seconds, when no sweep is due. Both expiry alert rules read that gauge, so this bounds how stale their input can get. A sweep reads the ledger too, so the gauge refreshes at whichever interval is shorter | `3600` |
| `DECPM_REWARD_MAX_CREATES` | Output contracts one `Delegation_Assign` may create, which bounds the coupons per transaction. Lower it if assigns start failing | `100` |
| `DECPM_REWARD_MIN_EXPIRY_MARGIN_SECS` | Time a coupon must have left before expiry to be assigned, in seconds. Guards against a coupon expiring mid-submission | `120` |
| `DECPM_EXTERNAL_PARTIES_TTL_SECS` | How long the External Parties list serves requests before a request starts the next topology scan, in seconds. A scan reads the whole topology store, so keep this in minutes | `300` |

All environment variables can also be passed as CLI arguments (e.g., `--canton-admin-host`).

### TLS to the participant

DecMan talks to the participant over two gRPC channels, the Admin API and the
Ledger API, and each is configured independently. Both default to plaintext
h2c, which is the right setting when the participant is only reachable over a
trusted private network — loopback, a Docker network, or a pod.

Turn TLS on per endpoint when the participant serves it:

```bash
# Participant behind a private CA (the usual case).
DECPM_CANTON_ADMIN_TLS=true
DECPM_CANTON_ADMIN_TLS_CA_CERT=/etc/decman/tls/canton-ca.pem
DECPM_CANTON_LEDGER_TLS=true
DECPM_CANTON_LEDGER_TLS_CA_CERT=/etc/decman/tls/canton-ca.pem
```

- **Publicly-issued certificate**: set only the `_TLS` flag. With no CA file
  the platform trust store is used.
- **mTLS**: add `_TLS_CLIENT_CERT` and `_TLS_CLIENT_KEY`. Setting one without
  the other is rejected at startup rather than silently ignored.
- **Certificate issued to a name you are not dialing** — e.g. a cert for a
  Kubernetes service DNS name while DecMan connects by IP: set `_TLS_DOMAIN`
  to the name on the certificate.

A mismatch between these settings and what the endpoint actually speaks
surfaces on the first call, because a plaintext client against a TLS listener
gets its connection closed on the first bytes. The connect error names the
variable to change in either direction, so `transport error` /
`BrokenPipe` on every Canton call is worth reading in full before digging
further.

### Admin API authentication

A participant can require a JWT on its Admin API. Splice 0.10.3 adds the
Helm values for this check, and Splice 0.11.0 turns it on by default. DecMan
uses the Admin API for topology, party hosting, DAR uploads and keys. Once
the check is on, every Admin API call without a token fails with
`UNAUTHENTICATED`.

DecMan gets its token with the OAuth2 client-credentials grant. It sends the
token on every Admin API call and gets a new one before the old one expires.
It takes the same kinds of value as the Splice validator app's
`splice-app-validator-participant-admin-api-auth` secret: the same URL and
audience, but its own client ID and secret.

```bash
DECPM_CANTON_ADMIN_AUTH_URL=https://<idp>/.well-known/openid-configuration
DECPM_CANTON_ADMIN_AUTH_CLIENT_ID=<DecMan's client id>
DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET=<DecMan's client secret>
DECPM_CANTON_ADMIN_AUTH_AUDIENCE=<the participant's adminApi.auth.targetAudience>
```

Set all four or none. `DECPM_CANTON_ADMIN_AUTH_SCOPE` is optional and needs
the other four. DecMan refuses to start when only some are set.

DecMan sends the token request to the scheme, host and port of the discovery
URL, whatever host the discovery document names. It follows no redirects.
The client secret goes to the IdP, and the token goes to the participant on
every call. Use `https` for the IdP and TLS on the Admin API (see
[TLS to the participant](#tls-to-the-participant)), unless that traffic stays
on a network you trust. Anyone who reads a token can use the Admin API until
the token expires, so keep its lifetime short.

The participant checks three things on each call. The IdP behind
`adminApi.auth.jwksUrl` must have signed the token. The token's `aud` must
include `adminApi.auth.targetAudience`. The token's `sub` must be
`adminApi.auth.user` or one of `adminApi.auth.additionalUsers`.

To set DecMan up:

1. Create an OAuth2 client for DecMan in the IdP behind `adminApi.auth.jwksUrl`.
   Do not reuse the validator app's client. With a shared client, the
   participant cannot tell the two apps apart, and one secret rotation
   breaks both.

   | IdP | Steps |
   |---|---|
   | Auth0 | Create a Machine to Machine application. Authorize it for the API whose identifier is the participant's `targetAudience`. |
   | Keycloak | Create a client with **Client authentication** on and **Service accounts roles** on. Add an **Audience** mapper with **Included Custom Audience** set to the participant's `targetAudience` and **Add to access token** on. |

2. Add the client's user to `adminApi.auth.additionalUsers` in the
   `splice-participant` Helm values. The user is the token's `sub` claim.
   - For Auth0 it is `<client id>@clients`.
   - For Keycloak it is the ID of the user `service-account-<client id>`,
     under **Users** in the realm.

   A participant run without the Helm chart lists the user in its Canton
   config, under `canton.participants.<name>.admin-api.auth-services`. Each
   entry of `users` takes a `user-id` and the `allowed-services` it may call.
   Copy the list from Splice's `_default_admin_api_user_allowed_services`;
   it holds every Admin API service DecMan calls.
3. Set the four variables on DecMan and restart it. DecMan logs the `sub`
   and `aud` of its first token. Check them against step 2.
4. Turn the check on. Set `adminApi.disableAuth: false` in the
   `splice-participant` values and `participantClient.adminApi.disableAuth:
   false` in the `splice-validator` values. An upgrade to Splice 0.11.0 also
   turns the check on.

Do steps 1 to 3 before step 4, and before any upgrade to Splice 0.11.0. A
DecMan without a token cannot use the Admin API once the check is on. When
it reads its participant ID from Canton at startup, the error names these
variables.

Splice's own validator app needs a client too. The
[Splice validator docs](https://docs.canton.network/global-synchronizer/deployment/validator-kubernetes#configuring-authentication)
cover that client and the participant's Helm values.

### Insecure mode (local development without an IdP)

For local development against a Canton configured with **unsafe (shared-secret) auth**, you can run without setting up Keycloak or Auth0 at all. Start the node with `--insecure` (or `DECPM_INSECURE=true`) and it will:

- accept **any** inbound token, so the admin UI needs no login, and
- mint an unsafe **HS256** token for Canton instead of fetching one from an IdP.

> [!WARNING]
> Insecure mode disables authentication entirely. It is for local development only — **never enable `--insecure` / `DECPM_INSECURE` in a shared or production deployment.** The node logs a warning at startup whenever it is on.

The token is signed and stamped from the `DECPM_CANTON_HMAC_*` variables above; point Canton's unsafe auth service at the same secret and audience so it accepts the token. With the defaults (`unsafe` / `https://canton.network.global`), `--insecure` alone is enough:

```bash
dec-party-manager -d ./development/participant-1 serve --insecure
```

This replaces the older `--features test-mode` build — no special build is required; the flag is honored by the standard release binary.

### Example `.env` File

```env
DECPM_NOISE_PORT=9001
DECPM_PUBLIC_ADDRESS=10.0.0.1
DECPM_CANTON_ADMIN_HOST=localhost
DECPM_CANTON_ADMIN_PORT=5002
DECPM_CANTON_LEDGER_HOST=localhost
DECPM_CANTON_LEDGER_PORT=5001
DECPM_CANTON_SYNCHRONIZER=global
DECPM_CANTON_NETWORK=devnet
```

### Network Peers

Peers are stored in the SQLite database and managed via the `/network-config` API endpoint:

```bash
# Configure peers
curl -X POST http://localhost:8081/network-config \
  -H "Content-Type: application/json" \
  -d '[
    {
      "participant_id": "participant1::1220abc...",
      "name": "Participant 1",
      "address": "10.0.0.1",
      "port": 9001,
      "public_key": "03ab12cd...",
      "party": null
    },
    {
      "participant_id": "participant2::1220def...",
      "name": "Participant 2",
      "address": "10.0.0.2",
      "port": 9002,
      "public_key": "02ef34ab...",
      "party": null
    }
  ]'

# Retrieve current peers
curl http://localhost:8081/network-config
```

- `participant_id`: Canton participant UID (e.g., `participant::1220...`)
- `name`: Display name
- `address`: Hostname or IP address for Noise connections
- `port`: Noise protocol port
- `public_key`: Hex-encoded secp256k1 public key (auto-populated from `/keys/status` endpoint)
- `party`: Canton party ID (populated after onboarding)

### Party Credentials

Per-party credentials (outbound OAuth for Canton, package IDs) are stored in the SQLite database and managed via the `/party-config` API endpoint. Either the Keycloak fields or the Auth0 fields are supplied — whichever matches the node's top-level provider:

```bash
# Keycloak (client_credentials)
curl -X PUT http://localhost:8081/party-config \
  -H "Content-Type: application/json" \
  -d '{
    "dec_party_id": "decparty::1220abc...",
    "member_party_id": "participant1::1220abc...",
    "user_id": "CoordinatorUser",
    "keycloak_url": "https://keycloak.example.com",
    "keycloak_realm": "my-realm",
    "keycloak_client_id": "my-client",
    "keycloak_client_secret": "secret-value"
  }'

# Auth0 M2M (client_credentials)
curl -X PUT http://localhost:8081/party-config \
  -H "Content-Type: application/json" \
  -d '{
    "dec_party_id": "decparty::1220abc...",
    "member_party_id": "participant1::1220abc...",
    "user_id": "CoordinatorUser",
    "auth0_domain": "tenant.us.auth0.com",
    "auth0_audience": "https://your-canton-api",
    "auth0_client_id": "m2m-client-id",
    "auth0_client_secret": "m2m-client-secret"
  }'

# Retrieve party config (secrets masked)
curl http://localhost:8081/party-config/decparty::1220abc...
```

#### Party credentials for the validator operator

An unhost archives the Splice contracts that this node's validator holds for an
external party. It acts as the party that `DECPM_VALIDATOR_OPERATOR_PARTY`
names, so that party needs a credential entry too. Store it like any other
entry, with the operator party in both party fields. The user must have
`actAs` for the operator party. The validator app's own ledger user has it.

```bash
curl -X PUT http://localhost:8081/party-config \
  -H "Content-Type: application/json" \
  -d '{
    "dec_party_id": "validator-operator::1220abc...",
    "member_party_id": "validator-operator::1220abc...",
    "user_id": "validator-app-user",
    "keycloak_url": "https://keycloak.example.com",
    "keycloak_realm": "my-realm",
    "keycloak_client_id": "validator-client",
    "keycloak_client_secret": "secret-value"
  }'
```

Party discovery skips this entry, because the operator party is not a
decentralized party.

## Workflows

### Creating a Decentralized Party (Onboarding)

1. Configure all participant nodes with each other's connection details via the `/network-config` API
2. Start all participant servers
3. On the coordinator's UI, click **Create Party**, enter a party ID prefix, and
   select the peers to invite
4. Optionally adjust the **Threshold** — how many of the party's owners must sign
   topology changes. It defaults to a majority (`ceil(owners / 2)`, shown and
   editable in the dialog). The **Confirmation threshold** is how many hosting
   nodes must confirm each transaction. It defaults to the threshold
5. The coordinator invites peers and orchestrates:
   - Cryptographic key generation (namespace + Daml signing keys)
   - Topology proposal creation (DNS and P2P mappings)
   - Multi-party signing
   - Proposal submission to Canton

### Deploying Contracts

1. From a party card in the UI, click **Deploy Contracts**
2. Upload DAR files via the file picker
3. Configure contract definitions (operator party, templates, fields)
4. The coordinator orchestrates:
   - DAR distribution and upload to all participants
   - Ledger submission preparation
   - Multi-party signing of submissions
   - Execution on the Canton ledger

### Removing a Participant (Kick)

1. From a party card, click **Kick Participant**
2. Select the participant to remove
3. The coordinator orchestrates:
   - Export current namespace state
   - Create updated topology proposals (reduced threshold, removed P2P mapping)
   - Multi-party signing by remaining members
   - Proposal submission

The kick never contacts the removed node, so its peer entry can be deleted
before or after the kick. For a node whose Noise key leaked, delete it first.
Each remaining member that must sign has to stay a configured peer of the
coordinator until the kick completes. A kick goes ahead without a member that
is not a peer when the reachable members still meet the threshold.

### Adding a Participant (Add Party)

1. Open the party, click **Add member** in the Participants section, and choose
   the participant to add
2. The coordinator orchestrates:
   - Key generation on the new member
   - Updated topology proposals (added owner + P2P mapping) signed by all members
   - ACS replication to the new member and clearing of its onboarding flag

The new member's participant is off the synchronizer during the replication.
See [Adding a Member to a Decentralized Party](docs/ADDING_A_MEMBER_TO_A_DECENTRALIZED_PARTY.md)
for the prerequisites and for what to do when a run fails.

### Changing the Threshold (Change Threshold)

1. From a party card, click **Change Threshold** and enter the new threshold,
   the new confirmation threshold, or both
2. The coordinator orchestrates:
   - Export current namespace state
   - Re-issue the DNS and P2P mappings with the new thresholds (same members)
   - Multi-party signing by a quorum of the current owners
   - Proposal submission

## API Endpoints

The table below is a curated subset. A complete, interactive API reference is available via the **Swagger UI at `/swagger-ui/`** (OpenAPI document at `/api-docs/openapi.json`) — but note this is only mounted when the node runs in [insecure mode](#insecure-mode-local-development-without-an-idp) (`--insecure`); a normal (secure) deployment does not expose it.

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/` | GET | Serves the React frontend |
| `/auth-config` | GET | Returns frontend auth configuration (Keycloak or Auth0) |
| `/node-config` | GET | Returns node configuration |
| `/network-info` | GET | Returns network info (DSO party, AmuletRules contract) |
| `/open-mining-round` | GET | Returns the newest open mining round from scan (needs `DECPM_SCAN_URL`) |
| `/operator-info` | GET | Returns DA Utility operator info |
| `/network-config` | GET | Returns network peer list (from SQLite) |
| `/network-config` | POST | Updates network peer list (saved to SQLite) |
| `/party-config/{dec_party_id}` | GET | Returns party credentials (secrets masked) |
| `/party-config` | PUT | Saves or updates party credentials (to SQLite) |
| `/decentralized-parties` | GET | Lists decentralized parties (filtered by `prefix` query param) |
| `/participants-status` | GET | Returns peer connectivity status |
| `/keys/status` | GET | Returns Noise keypair status |
| `/onboarding` | POST | Starts onboarding workflow |
| `/onboarding/status` | GET | Returns onboarding progress |
| `/contracts` | POST | Starts contracts workflow |
| `/contracts/status` | GET | Returns contracts progress |
| `/kick` | POST | Starts kick workflow |
| `/kick/status` | GET | Returns kick progress |
| `/add-party` | POST | Starts add-party workflow |
| `/add-party/status` | GET | Returns add-party progress |
| `/change-threshold` | POST | Starts change-threshold workflow |
| `/change-threshold/status` | GET | Returns change-threshold progress |
| `/rotate-key` | POST | Starts rotate-key workflow, which replaces this node's Daml key for a party |
| `/rotate-key/status` | GET | Returns rotate-key progress |
| `/workflows` | GET | Lists workflow instances and their lifecycle state |
| `/workflows/{instance_name}/dismiss` | POST | Dismisses a workflow instance |
| `/workflows/{instance_name}/retry` | POST | Retries a failed workflow instance |
| `/onboarding/cancel` | POST | Cancels the onboarding workflow |
| `/contracts/cancel` | POST | Cancels the contracts workflow |
| `/kick/cancel` | POST | Cancels the kick workflow |
| `/add-party/cancel` | POST | Cancels the add-party workflow |
| `/change-threshold/cancel` | POST | Cancels the change-threshold workflow |
| `/rotate-key/cancel` | POST | Cancels the rotate-key workflow |
| `/dars/cancel` | POST | Cancels the DARs distribution workflow |
| `/invitations` | GET | Returns pending workflow invitations |
| `/invitations/accept` | POST | Accepts a pending invitation |
| `/invitations/decline` | POST | Declines a pending invitation |
| `/auth/status` | GET | Returns authentication status for configured parties |
| `/auth/test` | POST | Tests outbound IdP authentication (Keycloak or Auth0, per party) |
| `/governance/confirmations` | GET | Returns governance confirmations grouped by action |
| `/governance/state` | GET | Returns governance state (GovernanceRules) |
| `/governance/confirm` | POST | Submits a governance confirmation |
| `/governance/execute` | POST | Executes a confirmed governance action |
| `/governance/expire` | POST | Expires a stale governance confirmation |
| `/governance/cancel` | POST | Cancels a governance confirmation |
| `/governance/hide` | POST | Hides an action that cannot be archived, on this node only |
| `/governance/unhide` | POST | Lists a hidden action again |
| `/services/provider` | GET | Returns ProviderService contracts |
| `/services/user` | GET | Returns UserService contracts |
| `/services/registrar` | GET | Returns RegistrarService contracts |
| `/contracts/query` | GET | Queries active contracts by template or interface; `include_payload=true` adds their decoded fields |
| `/packages` | GET | Returns configured package IDs for a party |
| `/token-standard-contracts` | POST | Queries token standard contracts |
| `/dars/upload` | POST | Uploads DARs to the current node only |
| `/dars/distribute` | POST | Distributes DARs across all participants |
| `/dars/distribute/status` | GET | Returns DARs distribution workflow progress |
| `/packages/vetted` | GET | Returns packages uploaded on this node |
| `/external-parties` | GET | Lists the external (co-validated) parties this node hosts |
| `/external-parties/{party_id}/unhost/preview` | GET | Admin: what an unhost would do now. Reports the serial to pin, the hosts that remain, the Splice contracts to archive, and any blocker. Writes nothing |
| `/external-parties/{party_id}/unhost` | POST | Admin: this node leaves the party. It archives its validator's Splice contracts for the party, then removes itself from the hosting mapping with its own key |
| `/external-parties/{party_id}/unhost-audit` | GET | One row per unhost attempt on this node, newest first |
| `/tenant-call-audit` | GET | Admin: one row per tenant call that wrote topology or state on this node, newest first. An ACS import gets a row at block 1, and a row when it completes or is abandoned. A final block that no open copy takes gets a row too. So does a call refused with 403 because the party is in the node's own namespace. Each row has the time, the key index, the key id, the endpoint, the party, the HTTP status and the error. The key id is the first 16 hex characters of the key's SHA-256. The party id and the error are capped at 256 and 1024 characters. `?party_id=` filters by party. `?limit=` sets the row count (default 100, at most 500) |
| `/v0/tenant/prepare` | POST | Wallet-facing: builds an external party's onboarding topology and returns the hash to sign |
| `/v0/tenant/execute` | POST | Wallet-facing: validates the wallet's signed topology, co-signs, and submits it |
| `/v0/tenant/{party}/status` | GET | Wallet-facing: reports whether this host has the party hosted yet |
| `/v0/tenant/{party}/state` | GET | Wallet-facing: the party's current serial, threshold and host count, so a caller can pin `base_serial` on the next write |
| `/v0/tenant/add-hosts/prepare` | POST | Wallet-facing: builds the serial-N+1 topology that adds hosts to an existing party |
| `/v0/tenant/add-hosts/execute` | POST | Wallet-facing: validates the wallet-signed add-hosts topology, co-signs, and submits it |
| `/v0/tenant/add-hosts/authorize` | POST | Adds hosts to a party whose namespace is a participant's key (a local or converted party). The owning node and each joining node authorize with their own keys |
| `/v0/tenant/{party}/acs/{target}` | GET | Wallet-facing: serves one block of the party's ACS scoped to a joining host (`?seq=`), for the wallet to relay. The host keeps the Canton export stream open between blocks |
| `/v0/tenant/add-hosts/import` | POST | Wallet-facing: feeds one relayed block straight into this host's open Canton import, clearing the onboarding marker when the final block lands |
| `/v0/tenant/threshold/prepare` | POST | Wallet-facing: builds a confirmation-threshold change |
| `/v0/tenant/threshold/execute` | POST | Wallet-facing: submits the wallet-signed threshold change |
| `/v0/tenant/threshold/authorize` | POST | Changes the threshold of a party whose namespace is a participant's key. Only the owning node can authorize it |
| `/v0/tenant/local-party/adopt-key/prepare` | POST | Wallet-facing: builds the conversion that gives a local party an owner-held signing key |
| `/v0/tenant/local-party/adopt-key/execute` | POST | Wallet-facing: co-signs and submits the owner-signed conversion |
| `/v0/tenant/unhost` | POST | Wallet-facing: asks this host to leave the party. The body names this host's own `participant_id`. The host removes only itself, with its own key |

A workflow cancel (`/…/cancel`) answers 409 while the coordinator writes topology, for example at a kick submit. The run keeps going. Cancel again when the write ends.

The `/v0/tenant/*` endpoints are the tenant API. They authenticate with a
separate tenant API key rather than the operator JWT, and are driven by
[`decman-wallet`](crates/decman-wallet/README.md). A caller sends the key as
`Authorization: Bearer <key>`. The node reads its keys from
`DECPM_TENANT_API_KEYS` and `DECPM_OPERATOR_API_KEYS`. With no keys set, it
refuses every tenant call outside insecure mode. The node checks the key
before it reads the body.

The node signs for a party in its own namespace with its own participant key.
So a call that acts on such a party needs an operator key, from
`DECPM_OPERATOR_API_KEYS`. A tenant key gets a 403 there. This covers the
`authorize` calls, the `execute` calls, the add-hosts `stage` and `publish`
calls, the key adoption, `unhost`, and both ACS relay calls.

Each key may make `DECPM_TENANT_RATE_LIMIT_PER_MINUTE` calls per minute. A
call past the limit gets a 429 with a `Retry-After` header that gives the
seconds to wait. One ACS copy sends a call for each block, so the ACS block
read (`/v0/tenant/{party}/acs/{target}`) does not count. An ACS block import
(`/v0/tenant/add-hosts/import`) counts only when it opens a copy, or when no
open copy takes it. So a copy that started is never refused partway.

## Development

This repository is a Cargo workspace with four crates under `crates/`:

- **`decman`** — the server (HTTP API, Noise P2P, Canton gRPC, workflows) and
  the embedded React frontend. Its binary is `dec-party-manager`.
- **`common`** — shared wire DTOs, the Canton-ID helpers, and the external-party
  fingerprint derivation, consumed by the other crates. Kept dependency-light;
  OpenAPI (`utoipa`) schema derives are behind its `openapi` feature.
- **`decman-cli`** — a client for the server: a terminal UI, and commands that
  print JSON for scripts and agents. See
  [crates/decman-cli/README.md](crates/decman-cli/README.md).
- **`decman-wallet`** — the client side of the tenant API (`/v0/tenant/*`): the
  library a wallet provider embeds to run a co-validated party from a key it holds
  itself, and to transact as it. See
  [crates/decman-wallet/README.md](crates/decman-wallet/README.md).

Workspace-wide `cargo` commands build all four; pass `-p decman` to act on
just the server (e.g. `cargo run -p decman -- serve`).

### Building

```bash
# Debug build
cargo build

# Release build
cargo build --release

# Run unit tests — includes the integration-test binary's helpers
# (Fixture, Scenario DSL); the end-to-end test itself is gated by
# `#[ignore]` and is invoked separately via run.sh below.
cargo test

# Run linter
cargo clippy --all-targets --all-features -- -D warnings

# Format code
cargo fmt
```

### Integration tests

The full integration test boots a Splice localnet (Docker), spawns 3
`dec-party-manager` instances, configures peers, and runs an end-to-end
governance workflow exercising onboarding, DAR distribution, governance
contract deployment, the token-custody / utility-onboarding / generic-vote
plugins, and the kick workflow.

The third instance drives the localnet's SV participant, which keeps its keys
in a mock AWS KMS ([`nsmithuk/local-kms`](https://github.com/nsmithuk/local-kms),
started by [`integration-tests/localnet-kms.yaml`](integration-tests/localnet-kms.yaml)).
Canton reaches it through `crypto.kms.endpoint-override`, and DecMan through
`AWS_ENDPOINT_URL_KMS`. The `kms_party_keys` phase checks that this node's
party keys live in the KMS and that its deploys sign through the KMS `Sign`
API ([docs/KMS_SIGNING.md](docs/KMS_SIGNING.md)). This node runs the strict
KMS rule. The other two have no KMS, so they run with
`DECPM_ALLOW_SOFTWARE_PARTY_KEYS=true`, and DecMan generates their party keys.

```bash
# Quiet mode (default) — focused Given-When-Then trace
./integration-tests/run.sh

# Verbose mode — full INFO from dec-party-manager + Canton/Noise libs
./integration-tests/run.sh --verbose

# Custom RUST_LOG (overrides both presets)
RUST_LOG=debug ./integration-tests/run.sh

# Help
./integration-tests/run.sh --help
```

#### Quiet mode (default)

Quiet mode is the recommended way to run the suite — it surfaces only
what a tester needs to verify a passing run, suppressing the
dec-party-manager INFO chatter and Canton/Noise convergence warnings.

The suite is organised into two layers:

- **Phases** — top-level workflow chunks, one file per phase in
  [`crates/decman/tests/common/phases/`](crates/decman/tests/common/phases/).
  [`crates/decman/tests/governance_workflows.rs`](crates/decman/tests/governance_workflows.rs)
  runs them in order, and each is logged as `INFO Phase: <name>`. The set
  covers the governance arc (`create_dec_party`, `distribute_dars`,
  `deploy_gov_core`, `token_custody`, `utility_onboarding`, `generic_vote`,
  `kick`), the add-party and external-party flows, and the chaos phases
  (restart / resume, cancel cascades, concurrent workflows).
- **Scenarios** — Given-When-Then story arcs built with the
  [`Scenario`](https://github.com/DLC-link/penelope) DSL from the `penelope`
  crate. Each scenario has its own header, indented step trace, and
  completion line. A phase runs one or more scenarios: most run a single
  one, while `utility_onboarding` runs eight (four propose-confirm-execute
  cycles — ProvisionProviderService, SetupUtility, Mint, Burn — plus four
  side-effect assertion scenarios).

A scenario may omit `Given` and/or `When` and contain only `Then`s.
That happens when the action has already been taken by an earlier
scenario in the same phase, and this scenario only needs to observe its
after-state — the four "side-effect assertion scenarios" in
`utility_onboarding` (`ProviderService visible`, `SetupUtility side
effects`, `Mint side effects`, `Burn side effects`) follow exactly this
pattern. The runner does **not** carry steps between scenarios; cross-
scenario state flows through the **`Fixture`**, which `Scenario::run`
borrows as `&mut Fixture`. An action-side scenario mutates the SUT and
records captured ids on the fixture (`f.provider_service_cid`,
`f.allocation_factory_cid`, etc.); a follow-up observation-side
scenario reads them back via `f.get_json(...)` and stores anything new
it captures on the same fixture for later scenarios to use.

Sample of a passing run:

```
==========================================
Running governance workflow e2e (Rust)
==========================================
running 1 test

INFO Phase: create_dec_party
INFO Using prefix: test-network-1
INFO   Scenario "create decentralized party test-network-1"
INFO     GIVEN no party at this prefix yet
INFO     WHEN  P1 posts /onboarding
INFO     THEN  Onboarding invitation visible on P2
INFO       ✓ (took 2.1s)
INFO     THEN  Onboarding invitation visible on P3
INFO       ✓ (took 0.0s)
INFO     WHEN  P2 + P3 accept Onboarding invitations
INFO     THEN  onboarding workflow reaches completed
INFO       ✓ (took 8.4s)
INFO     THEN  party visible in /decentralized-parties
INFO       ✓ (took 1.9s)
INFO   Scenario "create decentralized party test-network-1" complete (18.7s)

INFO Phase: distribute_dars
INFO   Scenario "distribute DARs"
INFO     GIVEN 3 DAR files on disk
INFO     WHEN  P1 uploads and distributes DARs
INFO     THEN  Dars invitation visible on P2
INFO       ✓ (took 1.4s)
INFO     THEN  Dars invitation visible on P3
INFO       ✓ (took 0.0s)
INFO     WHEN  P2 + P3 accept Dars invitations
INFO     THEN  dars/distribute workflow reaches completed
INFO       ✓ (took 5.6s)
INFO   Scenario "distribute DARs" complete (11.4s)

... (14 scenarios total) ...

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;
==========================================
Integration tests completed successfully!
==========================================
```

Each scenario follows the Given-When-Then DSL: `Given` is a precondition,
`When` is the test action, `Then` is the postcondition assertion (its
probe is polled until it observes the expected state or the per-step
deadline elapses). The deadline also cancels a probe call that is still
running when it passes. A failure renders as
`ERROR Scenario "<name>" failed at <KIND> "<step>"` with a chained
`anyhow` cause trail pinpointing the failing HTTP call.

The exact `RUST_LOG` quiet preset is:
```
warn,hyper_noise::server=error,
penelope=info,
governance_workflows::common::phases=info,
governance_workflows::common::chaos=info
```

The trace itself is rendered with a minimal format locally — just the message text, no timestamps, targets, levels, or structured fields. CI runs (auto-detected via the `CI` env var that GitHub Actions sets) get the full structured format with timestamps + structured fields for log archives and JSON parsing. To force the full format locally, set `INTEGRATION_TEST_FULL_LOG=1`.

#### Verbose mode

Use `--verbose` when diagnosing a stuck or failing run. Sets:
```
dec_party_manager=info,tokio_noise=error,hyper_noise=error,
governance_workflows=info,penelope=info
```

Surfaces all dec-party-manager INFO output (peer connections, Noise
handshakes, workflow internals). The cargo test runner is also INFO,
so individual test cases narrate.

#### Expected WARN noise during chaos phases

The chaos phases (`restart_coordinator_resume`, `restart_peer_resume`,
`invite_survives_peer_restart`, `retry_with_offline_peer`,
`restart_with_concurrent_kinds`, `peer_health_flip`) kill and restart nodes
on purpose. The lines below are the surviving nodes correctly reporting what
the test just did to their peers, so read them as part of the scenario rather
than as findings. Anything **not** on this list is worth a look.

(`peer_3_strikes_abort` is named G8 in the suite but is currently a skipped
stub — it needs a raw-Noise-frame injection harness — so it kills nothing and
emits none of this.)

Grep the message text to find these; the emitting function is named so the
reference survives the code moving.

| Line | Emitted by | Why it fires |
|---|---|---|
| `Failed to send <label> to <participant>: TCP connection failed: … Connection refused` | `handlers::workflows::broadcast_simple_message` | The peer was killed by the phase. One shared broadcast helper, so `<label>` is whichever message was in flight — `CancelInvite`, `RetryWorkflow`, an invite. |
| `Onboarding rejected: N missing peer mesh edge(s)` | `handlers::workflows::start_onboarding` | The mesh is genuinely incomplete while a node is down. |
| `Participant owner_key unresolved after onboarding` | `handlers::workflows::start_onboarding` | The run was interrupted before it reached key resolution. |
| `Best-effort CancelInvite to <peer> after decline failed` | `noise::server::broadcast_cancel_to_others` | Best-effort by name: the peer it would notify is the one that was killed. |

Each is a real condition the code detects correctly, which is why none is
downgraded — in production every one of them warrants a WARN. The two
alternatives weighed in #175, plumbing a "chaos window" hint down to the
emitting code or tagging the lines with a structured `chaos_expected` field,
both founder on the same point: the code emitting the warning has no way to
know that a test killed the peer.

When triaging a chaos-phase failure the signal is the scenario trace
(`ERROR Scenario "<name>" failed at <KIND> "<step>"`) and its `anyhow` cause
trail, not the WARN cluster around it.

#### Prerequisites

`docker`, `docker compose v2`, `jq`, `curl`, `lsof`. The script
verifies these up front and bails with a clear message if any are
missing or if a previous run leaked a manager process holding one of
the HTTP/Noise ports (8081–8083, 9001–9003).

### Integration tests on devnet

The same suite can also run against a real Canton devnet cluster, manually
triggered from a developer laptop. Useful for catching divergences between
localnet's docker-compose Canton and the clustered Canton that production
faces — auth shape, topology propagation, namespace ownership, etc.

```bash
./integration-tests/run.sh --target devnet
./integration-tests/run.sh --target devnet --verbose   # see DecMan INFO trace
```

The bringup is structurally identical to localnet (three bare-process DecMan
instances, same `wait_for_server` and `configure_peers` flow), except:
- No Docker localnet — Canton is the production-shaped cluster in the `devnet`
  EKS cluster, one participant per `canton-node-{1,2,3}` namespace.
- Canton gRPC admin (5002/5012/5022) and ledger (5001/5011/5021) ports are
  tunneled to localhost via `kubectl port-forward` (managed by
  `devnet.env.sh`'s `start_canton_tunnels`).
- DecMan auth uses real Keycloak (the `JwtValidator`), not the insecure-mode
  `MockValidator` localnet uses. The test runner mints its own bearer token
  via password grant; per-party workflows use M2M `client_credentials`.
- Member parties (`P{N}_MEMBER_PARTY_ID`) are pre-provisioned, not allocated
  during the test. CanActAs grants on the freshly-created dec party are
  issued via DecMan's `POST /auth/grant-rights` (Canton's gRPC
  `UserManagementService.GrantUserRights`).

#### Prerequisites

Beyond the localnet prerequisites listed above, you'll need:

1. **AWS SSO authenticated** against the account that owns the `devnet`
   cluster:
   ```bash
   aws sso login --profile bs-np   # or whichever profile your org uses
   ```
   Refresh before each run if your SSO session is past its TTL — symptoms
   are kubectl probes that hang or return "Token has expired"; the
   `start_canton_tunnels` step prints a clear error in that case.

2. **kubectl configured** with the `devnet` context:
   ```bash
   aws eks update-kubeconfig --name devnet-cluster --region us-east-1 \
     --profile bs-np --alias devnet
   ```
   Each participant runs as `svc/participant` in its own namespace,
   `canton-node-1` to `canton-node-3`. Override the context, the namespace
   prefix and the service name with `KUBE_CONTEXT_DEVNET`,
   `KUBE_NS_CANTON_PREFIX` and `KUBE_CANTON_SVC`.

3. **`kubectl` and `nc` on `$PATH`** (in addition to `jq`/`curl`/`lsof`).
   Docker is **not** required for the devnet path even though the current
   `check_prerequisites` still asks for it — see [#148][i148] /
   [Copilot review #6][cprev6] for the cleanup.

4. **Per-participant `.env` files** populated at
   `development/remote/participant-{1,2,3}/.env`. Templates with the full
   key shape, inline documentation, and sensible defaults for the
   deployment-config keys are checked in alongside as
   `participant-{1,2,3}/.env.example`. Copy and fill:
   ```bash
   for n in 1 2 3; do
     cp development/remote/participant-$n/.env{.example,}
   done
   # then edit each .env with the real Keycloak URL/realm/credentials and
   # the per-participant party IDs + M2M client secrets
   ```
   The real `.env` files are gitignored; only `.env.example` is tracked.
   Keys required by the integration test:
   - **Shared** (identical across all three): `DECPM_KEYCLOAK_URL`
     (DecMan and the runner append `/realms/{realm}`; include `/auth` only
     when the Keycloak still serves that legacy prefix),
     `DECPM_KEYCLOAK_REALM`, `DECPM_KEYCLOAK_CLIENT_ID`,
     `DECPM_KEYCLOAK_USERNAME`, `DECPM_KEYCLOAK_PASSWORD`.
   - **Per-participant** (`P{N}_*`): `MEMBER_PARTY_ID`, `MEMBER_USER_ID`,
     `MEMBER_KEYCLOAK_CLIENT_ID/SECRET` (workflow M2M client),
     `PARTICIPANT_ADMIN_KEYCLOAK_CLIENT_ID/SECRET` (admin M2M client,
     required by DecMan's `POST /auth/grant-rights`).

The bringup performs a Keycloak password-grant smoke check before spending
time on `cargo build`, so misconfigured credentials fail fast with a
human-readable error. To take a Keycloak value from a secret manager instead
of the `.env` files, set `DECPM_KEYCLOAK_URL_OVERRIDE`,
`DECPM_KEYCLOAK_USERNAME_OVERRIDE` or `DECPM_KEYCLOAK_PASSWORD_OVERRIDE`:
```bash
DECPM_KEYCLOAK_PASSWORD_OVERRIDE=$(op read op://vault/item/password) \
  ./integration-tests/run.sh --target devnet
```

#### Known issues

- **Canton-side `TOPOLOGY_NO_APPROPRIATE_SIGNING_KEY_IN_STORE` transient**
  fires intermittently on devnet — most reliably during chaos-phase
  restart-resume windows, when the kubectl-tunneled Canton synchronizer
  hasn't fully reconciled a just-restarted participant's signing keys.
  Transparently absorbed by the workflow step-retry budget
  ([`MAX_CONSECUTIVE_STEP_FAILURES`][step-retry] = 6 attempts × 2s = 12s);
  a single devnet IT run typically sees 4–6 such errors across 3 nodes
  and still passes end-to-end. If you raise the chaos phase count or
  see more than ~10 of these per run, consider bumping the const
  further or filing as a Canton-side performance regression.

[step-retry]: https://github.com/DLC-link/dec-party-manager/blob/main/crates/decman/src/consts.rs

[i148]: https://github.com/DLC-link/dec-party-manager/issues/148
[cprev6]: https://github.com/DLC-link/dec-party-manager/pull/142#discussion_r3241693561

#### Reward test against cbtc-network

`devnet_reward_e2e` runs only the CIP-104 reward phase, against the deployed
`cbtc-network` decparty. It onboards no decparty and votes on nothing. The
harness nodes assign the decparty's live coupons through its active
delegation. PQS must then show the new coupons at the delegation's split, by
value.

```bash
DECPM_IT_REWARD=1 \
DECPM_IT_REWARD_DECPARTY='cbtc-network::<namespace-fingerprint-hex>' \
DECPM_IT_PQS_URL="$(op read 'op://<vault>/<item>/<field>')" \
DECPM_E2E_TEST=devnet_reward_e2e \
  ./integration-tests/run.sh --target devnet
```

- `DECPM_IT_REWARD=1` confirms that the run may act on a shared decparty.
- `DECPM_IT_REWARD_DECPARTY` is the full party id of the deployed decparty.
- `DECPM_IT_PQS_URL` is a Postgres URL for devnet's `pqs_cbtc` database. The
  test opens read-only sessions only.

`run.sh` checks all three before it builds anything. `--target devnet` sets
`DECPM_IT_TARGET=devnet`, and the test refuses any other target. The
`.env.example` files document the two new variables too.

The run needs these conditions. The harness cannot create them.

1. Mode-B collection is paused for `cbtc-network`. Otherwise it sweeps the
   coupons to 0 before the harness can assign them.
2. Unassigned coupons have re-accumulated since the pause. They reappear
   within about one round.
3. The decparty has an active `CouponReassignmentDelegation`. It lists at
   least one harness member party (`P{N}_MEMBER_PARTY_ID`) as an assigner.
4. No other DecMan assigns the decparty's coupons during the run. The test
   checks that its own nodes did the assigning.
5. The harness nodes sweep on a short interval. `devnet.env.sh` already sets
   `DECPM_REWARD_AUTOMATION_INTERVAL_SECS=15`.
6. The member users already hold act-as and read-as rights on the decparty.
   The test grants no rights.
7. PQS indexes the `governance-rewards-automation-v1` package, so it holds the
   delegation.

The test checks these facts, in this order:

- PQS holds the decparty's active delegation, and it names the network's DSO.
- PQS shows unassigned coupons from that DSO.
- DecMan's own ledger read names the same delegation as PQS.
- `decman_reward_coupons_assigned_total` rises on a harness assigner node.
- Each coupon created with a beneficiary since the start goes to a beneficiary
  in the split. Every beneficiary holds the same number of coupons. Each
  beneficiary's total matches its percentage, within Daml's rounding.

The PQS check reads `creates()`, not `archives()`. A coupon therefore counts
before its beneficiary mints it. The test is `#[ignore]`d and is not a CI check.

### Frontend Development

```bash
cd frontend
npm install
npm run dev     # Development server with hot reload
npm run build   # Production build (output to dist/)
```

The frontend is embedded into the Rust binary at build time via `build.rs`, which
runs the Vite build. The wire types in `frontend/src/types.generated.ts` are
generated separately from the Rust DTOs (in `common` and the `decman` server) by
the `gen-types` binary (ts-rs). That file is gitignored, so on a fresh checkout
run `just gen-types` once before frontend-only work, otherwise the generated
TypeScript imports won't resolve.

## Docker Image

Release images are built and published by CI: pushing a `v<version>` tag (which
must match the crate version in `crates/decman/Cargo.toml`) runs the release
workflow, which builds the binary and pushes two images:
`public.ecr.aws/dlc-link/decentralization-manager:v<version>` and
`…:v<version>-nonroot`. They hold the same binary and differ only in runtime
identity — uid 0 versus uid 65532, with `DECPM_DIR` defaulting to `/` and
`/home/nonroot` respectively. One `Dockerfile` builds both; the nonroot job
overrides `BASE_TAG`, `RUNTIME_UID` and `DECPM_DIR_DEFAULT`. See the
[Deployment Guide](docs/DEPLOYMENT_GUIDE.md) for which to pick. The root
`Dockerfile` is that workflow's runtime wrapper — it copies in the CI-built
binary and does no compilation, so it is not useful for a local build.

To build an image from source locally, use the full-source build instead:

```bash
docker build --ssh default=$HOME/.ssh/id_ed25519 -f development/Dockerfile -t dec-party-manager .
```

## Deployment

The container image built above is self-contained. For a from-scratch
deployment walkthrough — Secret, Deployment + PVC, Service, and Ingress manifests
with all required configuration — see the [Deployment Guide](docs/DEPLOYMENT_GUIDE.md).

## Contributing

Contributions are welcome! See the [Contributing Guide](docs/CONTRIBUTING.md) for
development setup, coding standards, commit conventions, and the pull request
process. Please also review our [Code of Conduct](docs/CODE_OF_CONDUCT.md) and,
for vulnerabilities, our [Security Policy](docs/SECURITY.md).

## License

Licensed under the [Apache License 2.0](LICENSE).

## Feedback

Have feedback on the Decentralization Manager? Let us know via our
[feedback form](https://bitsafe.typeform.com/decman-feedback).
