# Self-hosting the DecMan dApp

This guide tells you how to build the DecMan dApp and serve it from your own
domain. The [index](README.md#terms) defines the terms.

## What a deployment is

The dApp is a static site. A deployment serves one HTML page and the files in
its `assets/` folder: JavaScript, CSS and a WebAssembly module. No code runs on
the server.

- The browser runs the whole dApp.
- The browser reaches an owner node only through the owner's wallet.
- The server holds no keys, no tokens and no ledger data.
- The proposals are contracts on the ledger. So the owners of one proposal can
  use different deployments.
- The browser keeps the login in session storage and the covalidators in local
  storage. Both belong to the origin of the deployment.

An owner can also run a deployment for themselves, for example on their own
computer.

## Build

You need these tools:

- Node.js `^20.19.0 || >=22.12.0`.
- A stable Rust toolchain with the `wasm32-unknown-unknown` target.
- [`wasm-pack`](https://github.com/wasm-bindgen/wasm-pack). CI uses version
  0.15.1.

Run these commands from the repository root:

```sh
rustup target add wasm32-unknown-unknown
cd crates/decman-dapp/frontend
npm ci
npm run build
```

`npm ci` installs the exact versions in `package-lock.json`. `npm run build`
first compiles the Rust code to WebAssembly with wasm-pack. Then it checks the
TypeScript and bundles the site with Vite. wasm-pack downloads a wasm-bindgen
CLI on its first build.

The result is in `crates/decman-dapp/frontend/dist`. Serve that folder.

Build only commits that passed CI. Record the commit of each build, so that you
know which code a deployment serves.

## Configuration

The build takes no configuration. It reads no environment variables and no
configuration file. The server needs no configuration for the dApp either.

Each owner sets two things in the browser:

- The wallet, at login.
- The covalidators, on the **Settings** page. See
  [Covalidators and `connect-src`](#covalidators-and-connect-src).

The covalidator form fills in localnet values, for example the public localnet
token. On any other network, the owner replaces them.

## Serve

Serve the `dist` folder with these rules:

1. Serve the dApp over HTTPS only, and redirect HTTP to HTTPS. Owners trust the
   page by its URL. Over HTTP, anyone on the network path can change the page.
2. Give the dApp its own origin, and serve no other application on it. Code on
   the same origin can read the dApp's storage. It can also send requests to
   the wallet as the dApp.
3. Serve the files at the root of the origin. The page loads its files from
   `/assets/`.
4. Serve `.wasm` files with the type `application/wasm`. With another type, the
   browser loads the module more slowly and logs a warning.
5. Answer 404 for a file that does not exist. The dApp keeps its pages in the
   URL hash, so the server needs no fallback to `index.html`.
6. Send the headers of the next section with every response.

### Response headers

| Header                             | Value                                 |
| ---------------------------------- | ------------------------------------- |
| `Content-Security-Policy`          | The policy in the next section        |
| `Strict-Transport-Security`        | `max-age=63072000`                    |
| `X-Content-Type-Options`           | `nosniff`                             |
| `Referrer-Policy`                  | `no-referrer`                         |
| `Cache-Control` for `/assets/`     | `public, max-age=31536000, immutable` |
| `Cache-Control` for all other URLs | `no-cache`                            |

- `Strict-Transport-Security` tells browsers to use only HTTPS for the dApp,
  for two years.
- `nosniff` stops the browser from guessing the type of a file.
- `no-referrer` keeps the URL of the dApp out of requests to other sites.
- `no-cache` makes the browser check `index.html` again on each visit. So a
  reload gets a new release.
- The name of each file in `/assets/` contains a hash of its content. So a
  browser can keep these files for a year.

### Content Security Policy

Use this policy:

```text
default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'
```

| Directive                              | Reason                                                                            |
| -------------------------------------- | --------------------------------------------------------------------------------- |
| `default-src 'none'`                   | Blocks each type of load that no other directive allows.                          |
| `script-src 'self' 'wasm-unsafe-eval'` | Loads scripts only from the deployment, and lets the browser compile WebAssembly. |
| `style-src 'self'`                     | Loads the stylesheet only from the deployment.                                    |
| `img-src 'self' data:`                 | Allows the page icon, which is an empty `data:` URL.                              |
| `connect-src 'self'`                   | Lets the browser fetch the WebAssembly module from the deployment.                |
| `base-uri 'none'`                      | Blocks a `<base>` element, which can change relative URLs.                        |
| `form-action 'none'`                   | Blocks form submissions. The dApp has no forms.                                   |
| `frame-ancestors 'none'`               | Stops other sites from showing the dApp in a frame.                               |

`'wasm-unsafe-eval'` allows only the compilation of WebAssembly. It does not
allow `eval` in JavaScript. Without it, the browser refuses to compile the
module. The dApp then shows "Could not load the WebAssembly checks" and stops.

`frame-ancestors 'none'` stops a site from hiding the dApp in a frame. Such a
frame can trick an owner into a click. A `<meta>` element cannot set
`frame-ancestors`, so send the policy as an HTTP header.

Test the policy with the wallets that your owners use.

### Covalidators and `connect-src`

The **Settings** page stands in for the approval that a covalidator gives by
itself. With it, the browser sends the hosting approval to the covalidator's
JSON Ledger API, with a URL and a token. The
[operator guide](OPERATOR_GUIDE.md#covalidators) describes this stand-in.

With the policy above, the browser cannot reach a covalidator on another
origin. To use the stand-in on your deployment, do one of these:

- Add the origin of the covalidator's JSON Ledger API to `connect-src`. That
  API must then allow requests from the origin of the dApp (CORS).
- Serve the covalidator's JSON Ledger API at a path of the dApp's origin,
  through a reverse proxy. The dApp accepts a path such as `/participants/sv`.
  The localnet dev server works this way.

The browser stores each covalidator token as plain text. Use the stand-in only
on test networks, with short-lived tokens.

### Example: nginx

This nginx configuration applies the rules above. Replace the host name, the
certificate paths and the `root` folder. Put the file in a folder that nginx
includes in its `http` block, such as `/etc/nginx/conf.d`.

```nginx
# Files in /assets/ have a hash in their name, so they never change.
# Browsers must check every other file again on each visit.
map $uri $dapp_cache_control {
    ~^/assets/ "public, max-age=31536000, immutable";
    default    "no-cache";
}

server {
    listen 80;
    server_name dapp.example.org;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl;
    server_name dapp.example.org;

    ssl_certificate     /etc/nginx/tls/fullchain.pem;
    ssl_certificate_key /etc/nginx/tls/privkey.pem;

    root /usr/share/nginx/decman-dapp;
    index index.html;

    add_header Content-Security-Policy "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'" always;
    add_header Strict-Transport-Security "max-age=63072000" always;
    add_header X-Content-Type-Options "nosniff" always;
    add_header Referrer-Policy "no-referrer" always;
    add_header Cache-Control $dapp_cache_control always;

    location / {
        try_files $uri $uri/ =404;
    }
}
```

nginx drops every `add_header` of the `server` block in a `location` block
that has its own `add_header`. So keep all headers in the `server` block, as
above.

Check the headers after each change. Use the name of the `.wasm` file in
`dist/assets`:

```sh
curl -sI https://dapp.example.org/
curl -sI https://dapp.example.org/assets/decman_dapp_bg-<hash>.wasm
```

The first answer must show the policy and `Cache-Control: no-cache`. The second
answer must show `Content-Type: application/wasm` and the long cache time.

## Upgrade

Follow these steps for each new release:

1. Build the new commit. Keep the list of files in its `dist/assets`.
2. Copy the new files of `assets/` next to the old files. Do not remove an old
   file yet.
3. Replace `index.html`.
4. Keep every file of the previous release for at least one day.
5. After that time, remove each file of `assets/` that is in no list of a
   build that you still serve.

Use the lists of files from step 1, not `index.html`, to find the files of a
release. The JavaScript loads the `.wasm` file, and `index.html` does not name
it.

This order keeps every file of the old release on the server. A browser can
load the old `index.html` before step 3 and request the old JavaScript or the
old `.wasm` file minutes later. It still finds them.

Test each upgrade with a late request for an old file. After step 3, request
the `.wasm` file of the old release:

```sh
curl -sI https://dapp.example.org/assets/decman_dapp_bg-<old hash>.wasm
```

The answer must show `200`.

Each owner gets the new release at the next reload.

### Check the transactions before an upgrade

Each proposal on the ledger holds the transactions and their combined hash
from the release that created it. Each browser builds the transactions of every
proposal again from the proposal's parameters. It refuses a proposal whose
transactions differ.

So a release that builds other transactions cannot use a proposal of an older
release. It lists the proposal as invalid, and its owners cannot sign or host
it. An upgrade of every deployment at the same time does not help, because the
old transactions stay on the ledger. The new release also leaves the party of
a complete old proposal off the **Parties** page. The party itself stays
hosted.

Before an upgrade, look for changes in the crates that build the transactions:

```sh
git diff --stat <old commit> <new commit> -- \
  crates/decman-dapp/src crates/decman-lib crates/common
```

If the command shows changes, do one of these before you deploy the release:

- Let the owners finish every open proposal. Each owner signs, and each host
  hosts the party. The proposer can also withdraw a proposal.
- Keep a deployment of the old release at a second URL. The owners finish
  their open proposals there. Keep it until no proposal of the old release is
  open and every host hosts each party.

### Move to a new origin

A browser keeps the login and the covalidators per origin. After a move, each
owner logs in again and adds the covalidators again. The proposals stay on the
ledger.

## Point a wallet to your deployment

The dApp finds wallets through events in the page. So each deployment works
with each CIP-103 wallet that supports these methods:

- `connect`, `status` and `getPrimaryAccount`.
- `signMessage`, with the `canton-topology-transactions` message type.
- `ledgerApi`, which passes the dApp's calls to the owner node.
- `prepareExecuteAndWait`.

A wallet that links to the dApp can link to the URL of your deployment instead.
An owner can also open your URL directly. The wallet then asks the owner to
connect the new site.

Give your owners the exact URL of your deployment. Tell them to check the URL in
the browser before they connect their wallet.

Planned: BitSafe hosts a reference deployment. Wallets can then offer its URL as
the default DecMan dApp URL.
