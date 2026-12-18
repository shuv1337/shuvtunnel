# ShuvTunnel fork boundary

ShuvTunnel is a maintained fork of [anomalyco/opentunnel](https://github.com/anomalyco/opentunnel).
Original design and implementation are by the OpenTunnel authors. Upstream provides the
MIT `LICENSE` file; git history and inherited release history are preserved.

Originally forked at `e0ce6c649a74c9293e1c09130f60efa1f8e06b97`; synchronized through
`2a550bf1` (`upstream/dev`, 2026-12-17). This adoption takes upstream's Rust relay server
(`crates/shuvtunnel-server`), Rust CLI/library, TypeScript SDK, certificate issuance/renewal,
website, and release pipeline. Existing tunnels are test data; there are no
backward-compatibility aliases or legacy Worker layers.

## Identity contract

| Surface | Fork identity |
| --- | --- |
| Product | ShuvTunnel / shuvtunnel / SHUVTUNNEL |
| Repository | `shuv1337/shuvtunnel` |
| npm CLI / binary | `shuvtunnel` |
| Rust crates | `shuvtunnel`, `shuvtunnel-cli`, `shuvtunnel-server` |
| Workspace / npm SDK scope | `@shuvtunnel/` |
| Native npm packages | `@shuvtunnel/cli-{linux,darwin}-{x64,arm64}` |
| TypeScript symbols / service keys | `ShuvTunnel*`, `@shuvtunnel/<package>/<Symbol>` |
| API / tunnel domain | `https://shuv.zip`, `<id>.shuv.zip` |
| Server domain variable | `SHUVTUNNEL_DOMAIN` |
| CLI environment | `SHUVTUNNEL_API`, `SHUVTUNNEL_PROFILE`, `SHUVTUNNEL_BIN_PATH`, `SHUVTUNNEL_CA_CERT` |
| Bridge subprotocol / HTTP API name | `shuvtunnel` |
| XDG directories | `shuvtunnel` |
| launchd / systemd | `zip.shuv.<profile>`, `shuvtunnel-<profile>.service` |

The CLI, SDK, protocol package, and published Rust crates share one fixed version,
synchronized by `packages/cli/script/version.ts` and `packages/client/script/version.ts`.
`crates/shuvtunnel-server` is deployed directly (`publish = false`) outside the npm/crates.io
release group. The website retains an above-the-fold fork note, an install-area upstream link,
link-preview attribution, and a closing credits section. Upstream's `LICENSE` copyright and
signature are explicitly attributed to the original work, not fork ownership.

## Deployment contract

`crates/shuvtunnel-server` replaces the retired Cloudflare Worker (`packages/server` and
`cloudflare.config.ts`) and serves the HTTP API, WebSocket bridge, blind-TLS SNI passthrough,
ACME DNS-01 certificate issuance/renewal, and the static Vite website build (`dist/website`).
The default Cloudflare DNS zone for `shuv.zip` is `c3873d6934c4d42ed652225530ad9cd6`;
self-hosted deployments configure `SHUVTUNNEL_DOMAIN` and `CLOUDFLARE_ZONE_ID` (or `DNS_HOOK`).
Tenant TLS keys and termination always stay local to the tunnel endpoint.

## Release setup

All release channels are implemented, but a source merge does not configure external
registries or publish artifacts. Before enabling them:

1. Configure npm ownership/trusted publishing for `shuvtunnel`, `@shuvtunnel/client`,
   `@shuvtunnel/protocol`, and all four native platform packages.
2. Configure crates.io ownership/trusted publishing for `shuvtunnel` and `shuvtunnel-cli`.
3. Create/configure `shuv1337/homebrew-tap` and its `HOMEBREW_TAP_KEY` deploy key.
4. Configure ownership of `shuvtunnel-bin` in AUR and its `AUR_KEY`.

GitHub release assets target `shuv1337/shuvtunnel`. CI writes run only in
`shuv1337/shuvtunnel`, and remain explicitly opt-in:

- `SHUVTUNNEL_NPM_PUBLISH=true` enables the release pipeline (`.github/workflows/release.yml`).
- `SHUVTUNNEL_DEPLOY_SERVER=true` enables Fly server deployment (`.github/workflows/deploy.yml`).

Build locally with `cargo install --path crates/shuvtunnel-cli --locked` or build a static
Linux relay binary with `cargo build --release --target x86_64-unknown-linux-musl -p shuvtunnel-server`.

## Upstream sync

The upstream source is the repository linked above (`dev` branch). Merge its commit history,
resolve toward upstream behavior, and apply the identity mapping to every new runtime,
manifest, fixture, distribution script, and deployment target. Do not restore legacy behavior.

Run `bun run check:fork` after changes. `bun run ready` checks source identity, builds
packages and website assets, and checks built outputs. Also run Rust and TypeScript tests
and CI's Rust formatting/clippy gates.
