# Dec Party Manager Deployment Guide

How to deploy a Dec Party Manager node to Kubernetes from scratch.

Configuration is supplied entirely through environment variables (no mounted TOML file or ConfigMap). The HTTP admin UI is served behind an Ingress and gated by an identity provider (Keycloak or Auth0), while the Noise transport port is exposed publicly so other participants can reach you. The node generates a Noise keypair on first start and persists its database and keypair on a PersistentVolume, so a node keeps its identity across restarts and image upgrades.

This guide assumes:
- One participant per cluster (the most common external setup).
- A working Kubernetes cluster with a Traefik (or other) Ingress controller.
- Access to a Keycloak realm (or Auth0 tenant) you control, or that an operator has set up for you.
- You already have a Canton participant node running and reachable from the cluster.

## Deployment at a glance

1. **Pull the latest image tag** and prepare the manifests (Secret, Deployment + PVC, Service, Ingress).
2. **Set up the identity-provider client** that gates the admin UI (one public SPA client per deployment).
3. **Apply the manifests** and let the node start clean.
4. **Share public keys** with the other participants and add them as peers in the UI.
5. **Enter party credentials** (per-party IdP client info) through the UI.

The longest step is usually the cross-team coordination needed to exchange Noise public keys once everyone is deployed.

## 1 — Get the image

The Dec Party Manager is published as a public container image:

```
public.ecr.aws/dlc-link/decentralization-manager:<tag>
```

Use the latest tagged release (for example `v1.6.2`). Pin the version explicitly — do not use `latest`. If your cluster cannot pull from Public ECR directly, mirror the image into your own registry first.

> [!NOTE]
> Releases before v1.6.0 were published under the old repository name,
> `public.ecr.aws/dlc-link/canton-decparty-manager`. That repository stays up for
> existing pins, but new releases only go to `decentralization-manager` — update
> your manifests when you upgrade.

The image is distroless: it contains the `dec-party-manager` binary (entrypoint
`dec-party-manager serve`, binary on `PATH`) and no shell or coreutils. Run
anything that needs `sh` — init containers, `kubectl exec` debugging, exec
probes — on a utility image such as `busybox`, not on this image. The
Deployment example below shows the pattern.

### Root or nonroot

Each release is published as two images:

| Tag | Runs as | `DECPM_DIR` default |
|---|---|---|
| `…:<tag>` | uid 0 (root) | `/` |
| `…:<tag>-nonroot` | uid 65532 | `/home/nonroot` |

They hold the same binary and take the same configuration; only the runtime
identity differs. **Prefer `-nonroot`.** It is what an admission policy that
inspects the image expects — a bare `runAsNonRoot: true` with no `runAsUser`
rejects the plain tag, because the image itself declares uid 0. The plain tag
stays for existing pins and for clusters that set `runAsUser` in the pod spec.

Neither one needs root: the binary binds 8080 and 9000, both above 1024, and
writes only under its data directory. Give the data volume an `fsGroup` so uid
65532 can write to it — the Deployment example does, and that example runs
either tag as 65532 because it pins `runAsUser` itself.

### Moving an existing node to uid 65532

A volume written by the root image holds root-owned files, and `fsGroup` does
not fix that on its own: it re-owns the contents to the **group** and adds group
write, but the user owner stays root. `data/noise.key` is the one that bites.
The node re-asserts mode 0600 on it at every start, and uid 65532 cannot chmod a
file it does not own, so the pod fails with `Failed to chmod key file`. Without
`fsGroup` it fails one step earlier, on the read.

Chown the volume once, with a throwaway root init container ahead of the
existing one:

```yaml
initContainers:
  - name: chown-data
    image: busybox:latest
    command: ["sh", "-c", "chown -R 65532:65532 /app"]
    securityContext:
      runAsUser: 0
      runAsNonRoot: false
    volumeMounts:
      - name: data
        mountPath: /app
```

Drop it again after one successful start — from then on the node owns
everything it writes. A namespace under the `restricted` Pod Security Standard
rejects that container; run the same `chown -R` from a one-off root pod that
mounts the PVC instead. A bind-mounted `docker run` has the same requirement and
the same fix.

> Releases up to and including **v1.6.2** shipped only the root image. To
> harden one of those without upgrading, do the one-time chown above, then set
> `runAsUser: 65532` and the same `fsGroup` on the pod; the binary never needed
> the privileges it had.

To check the version of a running pod:

```bash
kubectl -n <your-namespace> get deploy dec-party-manager -o jsonpath='{.spec.template.spec.containers[0].image}'
```

Bumping the tag in the Deployment manifest and re-applying is how you upgrade going forward. The application runs any required SQL migrations against its SQLite database automatically on startup, so a tag bump is the only operator step between releases.

## 2 — Set up the identity-provider client

The admin UI authenticates users through your identity provider using the **Authorization Code flow with PKCE**, so it needs a dedicated **public** client. Configure either Keycloak **or** Auth0 — the two providers are mutually exclusive at config-load time.

> [!WARNING]
> There is an `--insecure` / `DECPM_INSECURE` mode that bypasses the identity provider entirely (any inbound token is accepted and an unsafe shared-secret token is sent to Canton). It exists for local development against an unsafe-auth Canton and **must never be set in a production deployment.** Leave it unset (the default) for every environment described in this guide.

### Keycloak

You need a **public** client in your realm. The client ID you choose here is what goes into `DECPM_KEYCLOAK_CLIENT_ID` in the Secret below; there is no client secret to copy because public SPA clients don't have one.

In the Keycloak admin console, **Clients → Create client**:

| Setting | Value |
|---|---|
| Client type | OpenID Connect |
| Client ID | `dec-party-manager` (or any value — must match `DECPM_KEYCLOAK_CLIENT_ID`) |
| Client authentication | **Off** (public client) |
| Authentication flow | **Standard flow** on; everything else off |
| Root URL | `https://<your-ui-host>` |
| Home URL | `https://<your-ui-host>` |
| Valid redirect URIs | `https://<your-ui-host>/*` |
| Valid post-logout redirect URIs | `https://<your-ui-host>/*` |
| Web origins | `https://<your-ui-host>` (or `+` to derive from the redirect URIs) |

**Web Origins** is the one that catches people out: without it, the browser blocks the SPA's token requests with a CORS error and login silently fails. Set it to your UI host explicitly, or use `+` to mirror the redirect URIs.

In **Advanced → Proof Key for Code Exchange Code Challenge Method**, set the value to `S256`. The frontend always sends PKCE; Keycloak rejects the request if the client isn't configured to expect it.

If you set `DECPM_ADMIN_ROLE` in the Secret (recommended for any shared deployment), also create a realm role with that exact name and assign it to whichever users should have admin powers. Without `DECPM_ADMIN_ROLE` set, every authenticated user is treated as admin.

Per-party Keycloak clients used to fetch Canton ledger tokens are **different** — they are confidential clients (with a secret), one per decentralized party, and you wire them up through the admin UI in Step 5, not here.

### Auth0

If your organization already uses Auth0, you can run the admin UI against Auth0 instead of Keycloak. Set the `DECPM_AUTH0_*` trio in the Secret (and leave the `DECPM_KEYCLOAK_*` trio unset). The setup mirrors the Keycloak one: a public SPA application for the browser, plus an API resource whose identifier becomes the audience the SPA requests tokens for.

**1. Create the API** (Auth0 dashboard → **Applications → APIs → Create API**):

| Setting | Value |
|---|---|
| Name | `Decentralization Manager` (display only) |
| Identifier | `https://dec-party-manager/api` (or any unique URI — this is `DECPM_AUTH0_AUDIENCE`) |
| Signing algorithm | `RS256` |

The Identifier never needs to resolve — Auth0 treats it as an opaque string. Pick something stable; changing it later invalidates all issued tokens.

**2. Create the SPA application** (Auth0 dashboard → **Applications → Applications → Create Application**):

| Setting | Value |
|---|---|
| Application type | **Single Page Application** |
| Allowed Callback URLs | `https://<your-ui-host>` |
| Allowed Logout URLs | `https://<your-ui-host>` |
| Allowed Web Origins | `https://<your-ui-host>` |
| Token Endpoint Authentication Method | None (public client) |
| Grant Types | Authorization Code, Refresh Token |

In the application's **APIs** tab, **authorize** it against the API you just created so the SPA is allowed to request tokens with that audience.

**3. Fill the Secret** using values from the Auth0 dashboard:

- `DECPM_AUTH0_DOMAIN` = the tenant domain shown on the application page (for example `your-tenant.us.auth0.com` — no scheme).
- `DECPM_AUTH0_CLIENT_ID` = the application's **Client ID**.
- `DECPM_AUTH0_AUDIENCE` = the API **Identifier** from step 1.
- `DECPM_AUTH0_SCOPE` = extra space-separated scopes the SPA should request, when the admin role is granted as a resource-server scope (see **Admin role** below).
- `DECPM_JWT_ROLE_CLAIM` = a URI-namespaced claim owned by your deployment (for example `https://example.com/decman/roles`) when the admin role arrives as a custom claim.

**Allowed Web Origins** plays the same role as Keycloak's Web Origins — without it the browser blocks the SPA's token requests with CORS errors. Set it to your UI host; do not rely on Auth0 deriving it from callback URLs.

**Admin role**: Auth0 does not embed roles in access tokens by default, so with
`DECPM_ADMIN_ROLE` set you must pick one of the three carriers below. Create the
role under **User Management → Roles** and assign it to the appropriate users
first; the name must match `DECPM_ADMIN_ROLE` exactly.

*Option 1 — RBAC permissions (no Action needed, recommended).* On the API from
step 1, enable **RBAC** and **Add Permissions in the Access Token**, add a
permission named after your `DECPM_ADMIN_ROLE`, and grant it to the role. Auth0
then emits a `permissions` array that DecMan reads directly. Auth0 does not
filter that array by the scopes the SPA requested, so no further configuration
is required.

*Option 2 — RBAC scope.* Same API settings, but set
`DECPM_AUTH0_SCOPE=<your-admin-role>`. Auth0 returns a permission in `scope`
only when the client asked for it, and the SPA cannot ask for what the backend
never named. The scopes you list here are added to Auth0's default
`openid profile email`, not substituted for it.

*Option 3 — namespaced custom claim.* Add an Action under **Actions → Library →
Build Custom**, attached to the Login flow:

```js
exports.onExecutePostLogin = async (event, api) => {
  const roles = event.authorization?.roles || [];
  api.accessToken.setCustomClaim("https://example.com/decman/roles", roles);
};
```

Then set `DECPM_JWT_ROLE_CLAIM=https://example.com/decman/roles`, replacing the
example namespace with one controlled by your deployment. Auth0 silently drops
custom claims that are not URI-namespaced, so the namespace is not optional.

DecMan also reads the standard flat `roles`, `realm_access.roles`, and `scope`
carriers with no configuration at all.

## 3 — Apply the manifests

Below is the core single-participant manifest set. Replace every `<...>` placeholder with values for your environment, save as a file, and apply with `kubectl apply -f <file>.yaml`. Public exposure of the Noise port is environment-specific and is covered under "Service" below.

### 3a. Namespace (skip if it already exists)

```yaml
apiVersion: v1
kind: Namespace
metadata:
  name: <your-namespace>
```

### 3b. Secret (configuration)

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: dec-party-manager-secrets
  namespace: <your-namespace>
type: Opaque
stringData:
  # Public address that peers use to reach this node over the Noise transport.
  # Must be reachable from the public internet on the Noise port (9000 by default).
  DECPM_PUBLIC_ADDRESS: "<your-public-host>"

  # Canton participant node connection (Admin + Ledger gRPC APIs).
  DECPM_CANTON_ADMIN_HOST: "<canton-admin-host>"
  DECPM_CANTON_ADMIN_PORT: "5002"
  DECPM_CANTON_LEDGER_HOST: "<canton-ledger-host>"
  DECPM_CANTON_LEDGER_PORT: "5001"
  DECPM_CANTON_NETWORK: "mainnet"          # mainnet | testnet | devnet
  DECPM_CANTON_SYNCHRONIZER: "global"

  # Set when the participant serves its APIs over TLS. Point the CA vars at
  # the issuing CA if it is a private one; omit them to use the platform
  # trust store. See the environment table below for mTLS and SNI overrides.
  # DECPM_CANTON_ADMIN_TLS: "true"
  # DECPM_CANTON_ADMIN_TLS_CA_CERT: "/etc/decman/tls/canton-ca.pem"
  # DECPM_CANTON_LEDGER_TLS: "true"
  # DECPM_CANTON_LEDGER_TLS_CA_CERT: "/etc/decman/tls/canton-ca.pem"

  # Set when the participant requires a token on its Admin API, which
  # Splice 0.11.0 does by default. Same URL and audience as the validator
  # app's splice-app-validator-participant-admin-api-auth secret, with
  # decman's own client ID and secret. Set all four or none. See "Admin API
  # authentication" in the README.
  # DECPM_CANTON_ADMIN_AUTH_URL: "https://<idp>/.well-known/openid-configuration"
  # DECPM_CANTON_ADMIN_AUTH_CLIENT_ID: "<decman-admin-client-id>"
  # DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET: "<decman-admin-client-secret>"
  # DECPM_CANTON_ADMIN_AUTH_AUDIENCE: "<participant adminApi.auth.targetAudience>"

  # Keycloak (gates the admin UI).
  DECPM_KEYCLOAK_URL: "https://<your-keycloak-host>"
  DECPM_KEYCLOAK_REALM: "<your-realm>"
  DECPM_KEYCLOAK_CLIENT_ID: "<frontend-client-id>"

  # Optional: require a specific Keycloak role on every authenticated caller
  # before they can hit privileged endpoints (PUT /party-config, /kick, etc.).
  # If unset, every authenticated user is treated as admin — fine for a
  # single-operator deployment, dangerous for shared environments.
  # DECPM_ADMIN_ROLE: "decman-admin"

  # Optional: encryption key for secrets stored in the SQLite database
  # (Keycloak client secrets per party). Generate it with
  # `openssl rand -base64 32`; it is hashed with SHA-256 to derive the
  # actual 32-byte key. Without DECPM_KEY_STORE_KEY_FILE, it also protects
  # decman's copies of party Daml keys, and only a value of at least 32
  # characters does that. If unset, secrets are stored in plaintext in the DB.
  # DECPM_DB_ENCRYPTION_KEY: "<output of openssl rand -base64 32>"

  # Optional: tighten CORS to a specific origin if the UI is served from a
  # different host than the API (reverse-proxy / dev server). Defaults to
  # same-origin only, which is correct for the Ingress setup below.
  # DECPM_ALLOWED_ORIGIN: "https://<your-ui-host>"

  # Noise transport timeouts (seconds). Defaults are usually fine.
  DECPM_TIMEOUT_HANDSHAKE: "30"
  DECPM_TIMEOUT_MESSAGE: "120"
  DECPM_TIMEOUT_RETRY_ATTEMPTS: "3"
  DECPM_TIMEOUT_RETRY_DELAY: "5"
```

### 3c. Deployment + PersistentVolumeClaim

The PVC holds the SQLite database and the Noise keypair — keep it for the lifetime of the node. Deleting it regenerates the keypair (changing your public key, which forces every peer to re-add you) and wipes the peer list and party credentials.

```yaml
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: dec-party-manager-data
  namespace: <your-namespace>
spec:
  accessModes:
    - ReadWriteOnce
  resources:
    requests:
      storage: 1Gi
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: dec-party-manager
  namespace: <your-namespace>
  labels:
    app.kubernetes.io/name: dec-party-manager
spec:
  replicas: 1
  selector:
    matchLabels:
      app.kubernetes.io/name: dec-party-manager
  template:
    metadata:
      labels:
        app.kubernetes.io/name: dec-party-manager
        # A Prometheus-style collector reads `app` as the service name.
        app: dec-party-manager
      annotations:
        prometheus.io/scrape: "true"
        prometheus.io/path: "/metrics"
        prometheus.io/port: "9464"
    spec:
      # The app needs no root. Pinning runAsUser here means this works with
      # either published tag; with `-nonroot` it matches the image default.
      # fsGroup makes the mounted PVC group-writable by that uid, which is what
      # lets both the init container and the app create files under /app.
      securityContext:
        runAsNonRoot: true
        runAsUser: 65532
        runAsGroup: 65532
        fsGroup: 65532
      initContainers:
        - name: init-data
          image: busybox:latest
          command: ["sh", "-c", "mkdir -p /app/data"]
          # Inherits the pod securityContext above, so it runs as 65532 too.
          # busybox defaults to root, and with runAsNonRoot set the pod would
          # refuse to start if this container were left to that default.
          volumeMounts:
            - name: data
              mountPath: /app
      containers:
        - name: dec-party-manager
          # Append `-nonroot` for the image that runs as 65532 by itself.
          image: public.ecr.aws/dlc-link/decentralization-manager:<tag>
          imagePullPolicy: Always
          securityContext:
            allowPrivilegeEscalation: false
            capabilities:
              drop: ["ALL"]
            # The server writes only under its data directory, so a read-only
            # root filesystem should hold. Left commented because it has not
            # been proven against a live deploy: a dependency writing to /tmp
            # would surface only at runtime. Enable it, then watch one restart.
            # readOnlyRootFilesystem: true
          command:
            - dec-party-manager
            - -d
            - /app
            - serve
            - --host
            - 0.0.0.0
            - --port
            - "8080"
          ports:
            - name: http
              containerPort: 8080
            - name: noise
              containerPort: 9000
            - name: metrics
              containerPort: 9464
              protocol: TCP
          volumeMounts:
            - name: data
              mountPath: /app
            # The key that encrypts decman's copies of party Daml keys. It
            # lives apart from the data volume, so a copy of the volume alone
            # cannot decrypt them.
            - name: key-store
              mountPath: /etc/decman
              readOnly: true
          resources:
            requests: { memory: "128Mi", cpu: "100m" }
            limits:   { memory: "1Gi", cpu: "500m" }
          env:
            - name: RUST_LOG
              value: dec_party_manager=info,tokio_noise=error,hyper_noise=error
            # Logs are JSON on stdout by default. The collector indexes the
            # fields as attributes only where a log pipeline parses the line,
            # so this environment needs its own decman pipeline in dlc-infra.
            # Set DECPM_LOG_FORMAT=text for the console format instead.
            # Prometheus metrics are served on this port, separate from the API
            # port so the Ingress never exposes them. The listener answers any
            # caller that can reach it, so the port must stay inside the cluster.
            # Set 0 to disable.
            - name: DECPM_METRICS_PORT
              value: "9464"
            - name: DECPM_KEY_STORE_KEY_FILE
              value: /etc/decman/key-store.key
          envFrom:
            - secretRef:
                name: dec-party-manager-secrets
      volumes:
        - name: data
          persistentVolumeClaim:
            claimName: dec-party-manager-data
        # fsGroup above makes the file group-readable by the app.
        - name: key-store
          secret:
            secretName: dec-party-manager-key-store
            defaultMode: 0440
```

Create the key-store Secret once, before the first start. Keep a copy of the
key outside the cluster: decman cannot read its stored keys without it. On a
node with `DECPM_ALLOW_SOFTWARE_PARTY_KEYS`, decman generates party keys that
exist nowhere else. This key and a database backup are then the only way to
keep them.

```shell
openssl rand -base64 32 > key-store.key
kubectl -n <your-namespace> create secret generic dec-party-manager-key-store \
  --from-file=key-store.key
```

### 3d. Service

The deployment uses two Services. The first is a `ClusterIP` that backs the Ingress for the HTTP admin UI; the second is a `LoadBalancer` that exposes the Noise port (9000) to the public internet so peers can reach you. Splitting them keeps `DECPM_PUBLIC_ADDRESS` pointed at a stable, dedicated endpoint and avoids putting the admin UI on a raw load balancer.

Neither Service exposes the metrics port. The metrics listener has no
authentication, and it answers any caller that can reach it. Keep port 9464
inside the cluster: bind it to a private interface, or block it in the host
firewall or security group. An operator with no metrics collector should set
`DECPM_METRICS_PORT=0` instead, which serves nothing.

```yaml
apiVersion: v1
kind: Service
metadata:
  name: dec-party-manager
  namespace: <your-namespace>
spec:
  type: ClusterIP
  ports:
    - name: http
      port: 80
      targetPort: 8080
    - name: noise
      port: 9000
      targetPort: 9000
  selector:
    app.kubernetes.io/name: dec-party-manager
---
apiVersion: v1
kind: Service
metadata:
  name: dec-party-manager-noise
  namespace: <your-namespace>
  annotations:
    # AWS EKS example — use the cloud-provider annotation appropriate for
    # your cluster (or omit for a Classic ELB / on-prem MetalLB).
    service.beta.kubernetes.io/aws-load-balancer-type: "nlb"
spec:
  type: LoadBalancer
  ports:
    - name: noise
      port: 9000
      targetPort: 9000
      protocol: TCP
  selector:
    app.kubernetes.io/name: dec-party-manager
```

After applying, read the LoadBalancer's external hostname (or IP) with `kubectl -n <your-namespace> get svc dec-party-manager-noise` and set `DECPM_PUBLIC_ADDRESS` in the Secret to that value, then restart the Deployment so the new env is picked up. If you are not on EKS, replace the annotation with whatever your cluster's cloud-provider integration expects, or use a `NodePort` / MetalLB / external load balancer of your choice — the only requirement is that peers can reach port 9000 at `DECPM_PUBLIC_ADDRESS` over raw TCP. The HTTP UI does not need to be exposed publicly — it is reached through the Ingress (next).

### 3e. Ingress (Traefik example)

```yaml
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: dec-party-manager
  namespace: <your-namespace>
spec:
  ingressClassName: traefik
  rules:
    - host: <your-ui-host>
      http:
        paths:
          - path: /
            pathType: Prefix
            backend:
              service:
                name: dec-party-manager
                port:
                  number: 80
```

Adapt the `ingressClassName` and TLS configuration to your cluster's Ingress controller (nginx, Contour, etc.). Make sure `<your-ui-host>` resolves to the cluster and is registered as a valid redirect URI on your IdP client.

**Proxy timeout.** A governance write waits until the synchronizer decides on it. The mediator rejects the write only after its confirmation timeout when a confirming participant is offline. DecMan then answers with status 504 and a JSON body that names each party that did not confirm.

DecMan stops waiting for the ledger 130 seconds after a write starts. The ledger reads before a write and its submissions share those 130 seconds. When DecMan stops waiting, it answers with status 504 and says that the write may still complete. Set the response timeout of the Ingress or proxy to at least 150 seconds for every governance write, so DecMan's own answer reaches the caller. With ingress-nginx, for example, add these annotations to the Ingress:

```yaml
metadata:
  annotations:
    nginx.ingress.kubernetes.io/proxy-read-timeout: "150"
    nginx.ingress.kubernetes.io/proxy-send-timeout: "150"
```

A shorter proxy timeout only hides DecMan's answer. The write and its audit row still complete. A 504 without a JSON body comes from the proxy, and `GET /governance/audit` then shows the outcome.

### Apply

```bash
kubectl apply -f <each-of-the-above>.yaml
kubectl -n <your-namespace> rollout status deploy/dec-party-manager
```

Once the pod is `Running`, hit `https://<your-ui-host>` in a browser. Your identity provider should challenge for login.

## 4 — Establish peers

On first start the node generates a Noise keypair. None of the other participants know your public key yet, and you do not yet know any of theirs. The peer list is built by exchanging public keys out-of-band.

The UI makes the round-trip simple. For each participant in your network:

1. Open the **Network** panel.
2. Click **Share my data** — this copies your own peer entry (participant id, friendly name, public address, Noise port, public key) to the clipboard as JSON.
3. Send that JSON to your peer through whatever out-of-band channel you use (chat, email, ticket).
4. When a peer sends you their JSON, click **Paste from Clipboard** in your **Network** panel and save. The peer is added with all the right fields filled in.

Repeat with every participant. The "Participants Status" indicators turn green within seconds once both sides have added each other.

## 5 — Enter party credentials

For each decentralized party your node manages, open the "Party Config" dialog and enter the Keycloak settings (URL, realm, client ID, client secret). The application uses these to obtain Canton ledger tokens on behalf of each party.

## Configuration reference

Most variables have a default that's only useful for local development (loopback Canton, devnet, etc.). For a Kubernetes deployment you should set every variable in the "Set for K8s" column even when there is a code default — the defaults shown are what the binary falls back to if the variable is unset, not what your cluster wants.

| Variable | Code default | Set for K8s? | Notes |
|---|---|---|---|
| `DECPM_LISTEN_ADDRESS` | `0.0.0.0` | optional | Noise transport bind address |
| `DECPM_NOISE_PORT` | `9000` | optional | Noise transport port |
| `DECPM_HTTP_KEEP_ALIVE_SECS` | `75` | optional | HTTP idle connection timeout in seconds (`0` disables keep-alive). Set this above the proxy upstream idle timeout. |
| `DECPM_METRICS_PORT` | `9464` | optional | Prometheus metrics port, separate from the API port. `0` serves no metrics. The listener is unauthenticated, so keep the port off the public internet (see [Service](#3d-service)) |
| `DECPM_REWARD_AUTOMATION_INTERVAL_SECS` | `300` | optional | How often the CIP-104 reward automation sweeps each decparty for unassigned coupons |
| `DECPM_REWARD_EXPIRY_READ_INTERVAL_SECS` | `3600` | optional | How often the automation re-reads the backlog purely to refresh `decman_reward_oldest_unassigned_expires_in_seconds`. Both expiry alert rules read that gauge, so this bounds how stale their input can get. A sweep reads the ledger too, so the gauge refreshes at whichever interval is shorter |
| `DECPM_REWARD_MAX_CREATES` | `100` | optional | Output contracts one `Delegation_Assign` may create, bounding the coupons per transaction. Lower it if assigns start failing |
| `DECPM_REWARD_MIN_EXPIRY_MARGIN_SECS` | `120` | optional | Time a coupon must have left before expiry to be assigned |
| `DECPM_EXTERNAL_PARTIES_TTL_SECS` | `300` | optional | How long the External Parties list serves requests before a request starts the next topology scan. A scan reads the whole topology store, so keep this in minutes |
| `DECPM_PUBLIC_ADDRESS` | falls back to `DECPM_LISTEN_ADDRESS` | **yes** | Hostname peers use to reach this node from the public internet |
| `DECPM_CANTON_ADMIN_HOST` | `127.0.0.1` | **yes** | Canton Admin API host |
| `DECPM_CANTON_ADMIN_PORT` | `5002` | optional | Canton Admin API port |
| `DECPM_CANTON_LEDGER_HOST` | `127.0.0.1` | **yes** | Canton Ledger API host |
| `DECPM_CANTON_LEDGER_PORT` | `5001` | optional | Canton Ledger API port |
| `DECPM_CANTON_SYNCHRONIZER` | `global` | optional | Synchronizer name |
| `DECPM_CANTON_ADMIN_TLS` | `false` | optional | Speak TLS to the Admin API. Leave off for a participant reachable only over a trusted private network |
| `DECPM_CANTON_ADMIN_TLS_CA_CERT` | unset | optional | PEM of the CA that issued the Admin API certificate. Required when that CA is private; the platform trust store is used when unset |
| `DECPM_CANTON_ADMIN_TLS_CLIENT_CERT` | unset | optional | PEM client certificate, for an Admin API requiring mTLS. Set with the key |
| `DECPM_CANTON_ADMIN_TLS_CLIENT_KEY` | unset | optional | PEM client key matching the certificate |
| `DECPM_CANTON_ADMIN_TLS_DOMAIN` | unset | optional | Name to validate the Admin API certificate against, when it differs from the host — e.g. a certificate issued for a service DNS name while DecMan connects by IP |
| `DECPM_CANTON_ADMIN_AUTH_URL` | unset | when the participant requires an Admin API token | OIDC discovery URL of the IdP behind the participant's `adminApi.auth.jwksUrl`. Set with the next three |
| `DECPM_CANTON_ADMIN_AUTH_CLIENT_ID` | unset | with the URL | OAuth2 client that DecMan logs in as. Its token `sub` must be in the participant's `adminApi.auth.additionalUsers` |
| `DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET` | unset | with the URL | Secret of that client |
| `DECPM_CANTON_ADMIN_AUTH_AUDIENCE` | unset | with the URL | The participant's `adminApi.auth.targetAudience` |
| `DECPM_CANTON_ADMIN_AUTH_SCOPE` | unset | optional | Space-separated scopes, for an IdP that needs them |
| `DECPM_CANTON_LEDGER_TLS` | `false` | optional | As above, for the Ledger API |
| `DECPM_CANTON_LEDGER_TLS_CA_CERT` | unset | optional | |
| `DECPM_CANTON_LEDGER_TLS_CLIENT_CERT` | unset | optional | |
| `DECPM_CANTON_LEDGER_TLS_CLIENT_KEY` | unset | optional | |
| `DECPM_CANTON_LEDGER_TLS_DOMAIN` | unset | optional | |
| `DECPM_CANTON_NETWORK` | `devnet` | **yes** | `mainnet`, `testnet`, or `devnet` |
| `DECPM_SCAN_URL` | unset | optional | Base URL of a Splice scan API of the same network, up to and including `/api/scan`. A paid credential accept reads its open mining round and featured app right from it. A Canton Coin transfer proposal reads its factory and its choice context from it. Set it on every member node, because any member may propose or execute. Use an `https` URL, so a login in the URL never crosses the network in clear text. Errors and logs can show the path and the query of the URL, so keep secrets out of them. Unset turns both off |
| `DECPM_KEYCLOAK_URL` | unset | **yes**¹ | Keycloak server URL for frontend auth |
| `DECPM_KEYCLOAK_REALM` | unset | **yes**¹ | Keycloak realm |
| `DECPM_KEYCLOAK_CLIENT_ID` | unset | **yes**¹ | Keycloak client used by the SPA |
| `DECPM_AUTH0_DOMAIN` | unset | **yes**¹ | Auth0 tenant domain for frontend auth (mutually exclusive with `DECPM_KEYCLOAK_*`) |
| `DECPM_AUTH0_CLIENT_ID` | unset | **yes**¹ | Auth0 SPA client ID |
| `DECPM_AUTH0_AUDIENCE` | unset | **yes**¹ | Auth0 API audience targeted by SPA tokens |
| `DECPM_AUTH0_SCOPE` | unset | optional | Extra space-separated scopes the SPA requests, added to Auth0's default `openid profile email`. Needed only when the admin role is granted as an RBAC scope |
| `DECPM_JWT_ROLE_CLAIM` | unset | optional | Provider-specific JWT claim containing a role-name array; needed only when the admin role arrives as a namespaced custom claim |
| `DECPM_ADMIN_ROLE` | unset | recommended | IdP role required for privileged endpoints. If unset, every authenticated caller is treated as admin. |
| `DECPM_ALLOWED_ORIGIN` | same-origin | optional | CORS origin if UI host ≠ API host |
| `DECPM_DB_ENCRYPTION_KEY` | unset | recommended | Random value (hashed via SHA-256) protecting party secrets at rest. Generate it with `openssl rand -base64 32`. Without `DECPM_KEY_STORE_KEY_FILE`, it also protects decman's copies of party Daml keys, but only when it has at least 32 characters. If unset, secrets are stored in plaintext in the SQLite DB. |
| `DECPM_ALLOW_SOFTWARE_PARTY_KEYS` | `false` | on a node without KMS | Lets decman create party keys on a participant that keeps its keys in Canton's software vault. decman then needs its key store, and it generates each new Daml key there, so Canton never has to export it. Without it, such a node cannot create, join or rotate party keys. See [KMS_SIGNING.md](KMS_SIGNING.md) |
| `DECPM_KEY_STORE_KEY_FILE` | unset | recommended | File holding the key that encrypts decman's copies of party Daml keys, as 64 hex characters or the base64 of 32 bytes. Mount it from a Secret, apart from the data volume. When unset, decman derives the key from a `DECPM_DB_ENCRYPTION_KEY` of at least 32 characters. With neither, the key store is off. A move from the derived key to a file keeps the stored keys readable while `DECPM_DB_ENCRYPTION_KEY` stays set. Changing or losing the key makes decman export each key again, which a Splice 0.10 participant refuses by default. See [KMS_SIGNING.md](KMS_SIGNING.md) |
| `DECPM_TENANT_API_KEYS` | unset | optional | Comma-separated bearer keys for the tenant API (`/v0/tenant/*`). Set it only on a node that hosts external parties, or that joins a local party as a new host. The tenant API is off when this and `DECPM_OPERATOR_API_KEYS` are both unset. Keep the keys in the Secret |
| `DECPM_OPERATOR_API_KEYS` | unset | optional | Comma-separated bearer keys for this node's own operator on the tenant API. Only these keys may act on a party in this node's own namespace, such as when you add hosts to a local party. They also work on every other tenant call. Never give one to a wallet provider. Keep the keys in the Secret |
| `DECPM_TENANT_RATE_LIMIT_PER_MINUTE` | `120` | optional | Calls per minute that one tenant API key may make. A call past the limit gets a 429 with `Retry-After`. The ACS block read does not count. An ACS block import counts only when it opens a copy, or when no open copy takes it. `0` turns the limit off |
| `DECPM_VALIDATOR_OPERATOR_PARTY` | unset | optional | This node's Splice validator operator party. Set it on a node whose validator serves external parties. An unhost then archives the `ValidatorRight` and `TransferPreapproval` contracts this party holds for the party that the node leaves. The operator party also needs a party credential: see the README's [Party credentials for the validator operator](../README.md#party-credentials-for-the-validator-operator) |
| `DECPM_TIMEOUT_HANDSHAKE` | `30` | optional | Noise handshake timeout (seconds) |
| `DECPM_TIMEOUT_MESSAGE` | `120` | optional | Noise message timeout (seconds) |
| `DECPM_TIMEOUT_RETRY_ATTEMPTS` | `3` | optional | Connection retry attempts |
| `DECPM_TIMEOUT_RETRY_DELAY` | `5` | optional | Connection retry delay (seconds) |
| `DECPM_LOG_FORMAT` | `json` | optional | Leave it unset in a cluster, because the log pipeline parses JSON only. `text` gives the console format for local work |

¹ Required only for the chosen provider. Set the `DECPM_KEYCLOAK_*` trio **or** the `DECPM_AUTH0_*` trio, not both.

## Note: keeping the existing Noise keypair

If you would rather not regenerate your Noise keypair (so peers don't have to update their entry for you), you can preserve the keypair file from your old PVC. The keypair is stored as a file in the data directory (not in the SQLite database), so it survives a clean redeploy as long as you keep the same PVC mounted at `/app`.

The peer list and party credentials do **not** carry over: those live in the SQLite database, which the new format introduces. The first time the new application starts on the preserved PVC it will create a fresh database alongside the existing keypair file. You will still need to re-establish peers (Step 5) and re-enter party credentials (Step 6) — the only thing you save is the round-trip with peers having to update their entry for you.

## Upgrade notices

The web UI tells the operator when a newer release exists. The operator's
browser reads `version-policy.json` from
`raw.githubusercontent.com/DLC-link/decentralization-manager/main/` once an
hour. The node itself makes no outbound request.

- A light grey banner means a newer release exists. The operator can dismiss it
  until the next release.
- A black banner means this node runs below the minimum supported version.
  The operator cannot dismiss it. Upgrade the node to remove it.

A browser that cannot reach GitHub shows no banner. Everything else works as
before.

## Upgrading an existing mesh to concurrent workflows

The concurrent multi-instance workflow release changes the **Noise wire
format**: every frame now starts with a protocol-version byte and carries an
instance-routing field. Frames from older builds are rejected with an explicit
"protocol version mismatch" error (and old builds cannot parse new frames). A mixed-version mesh
does not degrade gracefully — every cross-node call (heartbeats, invites,
workflow commands) fails until all nodes run the same side of the change.

**Upgrade lockstep, not rolling:**

1. Ensure no workflow is in flight on any node (finish or cancel + dismiss
   everything in the feed).
2. Stop **all** dec-party-manager processes in the mesh.
3. Upgrade every node to the new image/binary.
4. Start them all again. SQLite migrations `000013` (drops the
   one-InProgress-run-per-kind index) and `000014` (adds
   `coordinator_instance` to `workflow_runs`) apply automatically on boot.

Peer-side rows created before the upgrade have no `coordinator_instance`;
their resumed command streams route via a single-active-run fallback, which
cannot be disambiguated if the coordinator is already running several
workflows — another reason to upgrade with nothing in flight.

Both directions of the incompatibility are guarded at runtime: a 0.1.9+
coordinator refuses to start a workflow (409, naming the peers) unless every
invitee positively reports >= 0.1.9, and a 0.1.9+ node denies requests from
older builds with an explicit version-mismatch error in its logs.

Downgrading requires reversing migration `000014` and `000013`; note the
`000013` down-migration fails while concurrent InProgress rows exist (finish
or dismiss them first).

## Upgrading to Splice 0.10

Splice 0.10 runs Canton 3.7. Two of its changes need decman in place first.

- **Key export.** Canton 3.7 refuses to export a vault key by default, and
  decman signs contract deploys with each party's Daml key. Deploy this decman
  version, with the key-store Secret from step 3c, before the participant
  moves to 0.10. decman then copies every key while export still works. Check
  the log for `Copied this node's Daml key for <party> into DecMan's key store`
  before you upgrade the participant.
- **Protocol version 37.** From protocol version 37, Canton writes
  `PartyToParticipant` transactions in `v31`, which an older decman cannot
  decode. Every member needs this decman version before the synchronizer moves
  to protocol version 37.
- **Hosts that Canton adds.** Canton 3.7 can add a host to a party in the
  `NOMINATED` or `FREEZING` state, before the host serves the party. decman
  cannot read the party's mapping while a host is in either state. Its
  workflows for that party fail until the host is onboarding or active.
  decman itself never proposes these states.
- **Downgrade.** This version adds migration `000028`. An older decman
  refuses to start on a database that holds a migration it does not know.
  Before you downgrade, run the `000028` down migration or restore the
  database from before the upgrade. The down migration drops
  `party_key_store`, which deletes decman's copies of the keys. The vault
  keeps its copies.

- **KMS for new keys.** From this version, decman creates party keys only on a
  participant that keeps its keys in a KMS. Onboarding, add-party and
  rotate-key refuse any other participant. Set
  `DECPM_ALLOW_SOFTWARE_PARTY_KEYS=true` on each decman whose participant has
  not moved to KMS yet, before you upgrade it. Otherwise that node can no
  longer create or join a party. With the setting, decman generates each new
  Daml key itself, so the node needs no key download for new parties. decman
  logs at boot which rule applies. Existing parties keep signing with their
  stored keys.
  [KMS_SIGNING.md](KMS_SIGNING.md) explains the rule and how to rotate a key
  into KMS.
- **Rotation needs every member upgraded.** decman starts a key rotation only
  when every other member runs a version that knows the workflow. It refuses
  with a 409 that names the members to upgrade.
- **Downgrade from rotate-key.** This version adds migration `000031`, which
  adds a column to `pending_invitations`. Run its down migration before you
  downgrade.
- **Downgrade with generated keys.** This version adds migration `000032`,
  which holds the Daml keys decman generated. Canton's vault has no copy of
  them, so do not run its down migration while a party uses one. A downgraded
  decman still signs with the copies in `party_key_store`, but cannot create
  new keys this way.

A participant that upgraded before its decman needs key download until
decman holds the keys. Set `enableKeyDownload: true` in the
`splice-participant` Helm values. A participant without the chart sets
`canton.parameters.enable-key-download = yes`.
[KMS_SIGNING.md](KMS_SIGNING.md) explains that case and its risk.

## Admin API authentication (Splice 0.10.3 and later)

A participant can require a JWT on its Admin API. Splice 0.10.3 adds the
Helm values for this check, and Splice 0.11.0 turns it on by default. A
decman without a token then fails every Admin API call with
`UNAUTHENTICATED`.

Set decman up before the participant turns the check on:

1. Deploy a decman version that has the `DECPM_CANTON_ADMIN_AUTH_*`
   variables.
2. Create an OAuth2 client for decman and add its user to the participant's
   `adminApi.auth.additionalUsers`. The
   [README](../README.md#admin-api-authentication) shows how for Auth0 and
   Keycloak.
3. Set the four `DECPM_CANTON_ADMIN_AUTH_*` variables in the Secret from
   step 3b and restart decman. Check the log line `Got the first Canton
   Admin API token`. It shows the `sub` the participant must accept.
4. Turn the check on: `adminApi.disableAuth: false` in the
   `splice-participant` values and `participantClient.adminApi.disableAuth:
   false` in the `splice-validator` values. An upgrade to Splice 0.11.0 also
   turns it on, so finish steps 1 to 3 before that upgrade.

A participant without the check ignores the token, so decman can carry the
credential before the participant needs it.

## Legacy party-key retirement

This release bumps the Noise protocol from 0xD2 to 0xD3 to require contract
deployment-intent verification and legacy-key retirement. Finish or cancel active
workflows, stop all members, upgrade the whole mesh, then restart it. Old peers
cannot accept the new invitations or signing commands, and mixed versions fail
the workflow health preflight. Previously accepted Contracts invitations without
commitments must be restarted after the upgrade.

Add-member, remove-member, and threshold-change workflows now end with a
`RetireLegacyKeys` phase. Once inline `PartyToParticipant` signing keys are
effective, members authorize removal of the obsolete `PartyToKeyMapping` under
the current namespace threshold. A workflow completes only after the removal
is visible on Canton. Parties without a legacy mapping skip this phase.

Upgrade participating members before running these workflows. If retirement
times out, bring enough upgraded namespace owners online and retry the failed
workflow; it resumes at cleanup without repeating the applied topology change.
The inline keys remain authoritative while cleanup is pending.

## Troubleshooting

- **Pod is `CrashLoopBackOff`**: `kubectl logs` will usually show a missing required env var. Compare against the configuration reference above.
- **UI loads but login fails**: confirm `<your-ui-host>` is registered as a valid redirect URI on your IdP client, and that the `DECPM_KEYCLOAK_*` (or `DECPM_AUTH0_*`) env vars match the IdP. For Auth0, the SPA application must also have the configured audience listed in its Allowed Callback / API Authorization.
- **Peers shown as unreachable**: check that the Noise port (9000) is exposed publicly, that `DECPM_PUBLIC_ADDRESS` resolves to that endpoint, and that the peer has your current public key.
- **Every Canton call fails with `transport error` / `BrokenPipe`, immediately and permanently**: the channel's TLS setting does not match what the endpoint speaks. A plaintext client against a TLS listener has its connection closed on the first bytes, which looks identical to the participant being down. Confirm with `grpcurl -plaintext <host>:<port> list` — if that fails but `grpcurl <host>:<port> list` succeeds, the endpoint is TLS: set `DECPM_CANTON_ADMIN_TLS=true` (and `DECPM_CANTON_LEDGER_TLS=true` for the ledger API), plus `..._TLS_CA_CERT` when a private CA issued the certificate. The connect error message names the variable to change in either direction.
- **Privileged endpoints return 403**: you have `DECPM_ADMIN_ROLE` set but the calling user doesn't have that role assigned in the IdP, or the role never reaches the token. On Auth0, decode the access token and check for the role in `permissions`, `scope`, or your `DECPM_JWT_ROLE_CLAIM`; a token carrying only `openid profile email` means no carrier is configured (see **Admin role**). Correct the carrier, grant the role, or unset the admin-role gate.
