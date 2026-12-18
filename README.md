# ShuvTunnel

ShuvTunnel is a blind TLS tunnel. Each client receives a unique
`<id>.shuv.zip` hostname (or `<id>.<domain>` on self-hosted servers) and terminates TLS locally, so the server never
holds the certificate private key or sees HTTP plaintext.

This is a maintained fork of [anomalyco/opentunnel](https://github.com/anomalyco/opentunnel).
See [FORK.md](FORK.md) for the identity contract, attribution, and release setup.

## Installation

The native release pipeline supports these installation methods. Availability depends
on completing the fork's [release setup](FORK.md#release-setup); published npm 0.1.0
is the old TypeScript CLI. Before publication, build this revision with
`cargo install --path crates/shuvtunnel-cli --locked`.

```bash
curl -fsSL https://shuv.zip/install | sh
brew install shuv1337/tap/shuvtunnel
yay -S shuvtunnel-bin                  # Arch Linux (AUR)
npm install -g shuvtunnel              # or bun / pnpm
cargo install shuvtunnel-cli
```

The pipeline attaches prebuilt binaries for Linux and macOS (x64 and arm64) to each
[GitHub release](https://github.com/shuv1337/shuvtunnel/releases).

Then route a local port. This creates the tunnel on first use, starts the
background service, and prints the route's URL:

```bash
shuvtunnel route add 3000
# Added route 21992cc9713e5fc5 → 127.0.0.1:3000
# https://21992cc9713e5fc5.<id>.shuv.zip
```

Routes get a random 16-character name by default. Route names never appear in
public certificate logs, so the URL can't be guessed, but anyone you share it
with can reach the service: it is not authentication. Pass `--name api` for a
readable name instead.

To let the application see each visitor's address, pass `--proxy-protocol v1`
or `--proxy-protocol v2`: the client then sends a PROXY protocol header with
the visitor's address before each connection's data. Enable it only if the
application expects that header; see
[docs/trust-boundary.md](docs/trust-boundary.md#proxy-protocol).

See [packages/cli](packages/cli) for the full command reference.

## Corporate proxies / custom CAs

Behind a TLS-inspecting proxy (Zscaler, Netskope, Cato, …), the CLI trusts the
proxy's CA when it is installed in the OS trust store; nothing to configure.
`SSL_CERT_FILE` and `SSL_CERT_DIR` are honored. To trust a specific CA instead,
pass `--ca-cert <path>` or set `SHUVTUNNEL_CA_CERT` to a PEM file with one or
more certificates. This only concerns the connection to `shuv.zip`;
visitor traffic is still decrypted only on your machine. An HTTP proxy in
`HTTPS_PROXY` (or `ALL_PROXY`, minus `NO_PROXY`) carries both the API calls
and the bridge. See
[packages/cli](packages/cli#corporate-proxies--custom-cas) and, for the SDK,
[packages/client](packages/client#corporate-proxies--custom-cas).

## Self-hosted servers

Set `SHUVTUNNEL_API` to your server's URL to point the CLI and every app
built on the SDK at it (an explicit `api` option in the SDK still wins).
To run the server yourself, see [docs/server.md](docs/server.md#self-hosting).

## Architecture

The hosted service is one Rust binary, `crates/shuvtunnel-server`
([docs/server.md](docs/server.md)):

- It accepts public TCP on 443 and reads only the TLS ClientHello. A tunnel
  hostname (`<id>.shuv.zip` or `<route>.<id>.shuv.zip`) is carried,
  still encrypted, over the tunnel's bridge WebSocket to the client that
  claimed the route.
- `shuv.zip` itself is terminated with the server's own certificate and
  serves the HTTP API, the bridge WebSocket, and the website.
- Tunnel records, certificate state, and durable issuance jobs live in MySQL 8.
- Certificates come from ZeroSSL over ACME with DNS-01 challenges in the
  Cloudflare-hosted zone (or another ACME CA / DNS hook on self-hosted servers),
  and renew 30 days before expiry.
- The local client owns the certificate private key, terminates TLS, and
  forwards decrypted traffic to the local application unchanged. The
  application sees a loopback peer and the visitor's own headers, so it must
  not treat tunneled requests as local; see
  [docs/trust-boundary.md](docs/trust-boundary.md). A route can opt in to a
  PROXY protocol header carrying the visitor's address.

There are two client implementations that share one protocol:

| Path | What it is |
| --- | --- |
| `crates/shuvtunnel` | Rust client library and wire types, published as `shuvtunnel` on crates.io |
| `crates/shuvtunnel-cli` | The `shuvtunnel` CLI and per-profile background service |
| `crates/shuvtunnel-server` | The hosted/self-hosted relay service: SNI routing, bridges, API, certificates (not published) |
| `packages/client` | TypeScript SDK (`@shuvtunnel/client`), compiled to JavaScript for Bun, Node, and Deno |
| `packages/protocol` | TypeScript schemas, bridge framing, and the HTTP API contract |
| `packages/website` | The landing page, built with Vite and served by the server |
| `packages/cli` | npm launcher and publish script for the Rust CLI |

The wire protocol and on-disk layout are specified in
[docs/protocol.md](docs/protocol.md). Both clients are tested against the
shared vectors in `spec/vectors`, so a change to the protocol must update the
spec, the vectors, and both clients.

## Deployment

`Dockerfile` builds `shuvtunnel-server` and the website into one image (or compile
a static Linux binary directly with `cargo build --release --target x86_64-unknown-linux-musl -p shuvtunnel-server`).
See [docs/server.md](docs/server.md) for runtime configuration and self-hosting.

## Development

```bash
bun install
bun run ready     # Fork boundary checks, TypeScript builds, and the website (dist/website)
bun run test      # Rust and TypeScript tests
```

Run the server locally against MySQL 8 in Docker, with its insecure built-in
test CA, serving the whole app on plain HTTP:

```bash
docker run -d --name st-mysql -e MYSQL_ROOT_PASSWORD=shuvtunnel -e MYSQL_DATABASE=shuvtunnel -p 3306:3306 mysql:8.0
mkdir -p .local
DATABASE_URL=mysql://root:shuvtunnel@127.0.0.1:3306/shuvtunnel \
  ISSUER=local LOCAL_CA_FILE=.local/local-ca.pem SHUVTUNNEL_DOMAIN=localhost \
  WEBSITE_DIR=dist/website TLS_LISTEN='[::]:8443' HTTP_LISTEN='[::]:8080' HTTP_MODE=serve \
  cargo run -p shuvtunnel-server
```

The server tests use the same container: `TEST_DATABASE_URL=mysql://root:shuvtunnel@127.0.0.1:3306/shuvtunnel cargo test -p shuvtunnel-server`
(without it they skip).

`*.localhost` resolves to the loopback address on most systems, so tunnels are
reachable at `https://<route>.<id>.localhost:8443` (trust
`.local/local-ca.pem`). Point the CLI at it in a second terminal after starting
a local HTTP application on port 4096:

```bash
export SHUVTUNNEL_API=http://localhost:8080
bun run shuvtunnel route add 4096
```

`bun run dev` serves the website with hot reload on `http://127.0.0.1:4190`
and proxies `/api` to that server.
