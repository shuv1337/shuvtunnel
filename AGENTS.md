- This codebase uses Effect v4 (`4.0.2`, pinned by the root catalog and `bun.lock`), which has different APIs from Effect v3.
- Do not rely on your own knowledge of Effect v3 (e.g. don't guess service/layer patterns).
- The source of truth for Effect APIs is the pinned copy that `bun install` puts in `node_modules/effect`. Search it for similar services, layers, and composition patterns, and copy those.
- `bunfig.toml` enables exact dependency versions.
- Run commands in the most granular package you are testing, not at the root (e.g. `cd packages/protocol && bun run build` instead of `bun run ready` from the root).
- Common commands: `bun run ready` (fork checks + build for production), `bun run test` (run tests).

## Clients

- There are two client implementations: Rust (`crates/shuvtunnel`) and the TypeScript SDK (`packages/client`). The SDK and `@shuvtunnel/protocol` publish only their built `dist` (JavaScript and declarations), never TypeScript sources, and take `effect` as a peer dependency.
- The CLI and background service are Rust (`crates/shuvtunnel-cli`). `packages/cli` only contains the npm launcher and the publish script that generates the per-platform packages.
- The CLI, the SDK (`@shuvtunnel/client`), `@shuvtunnel/protocol`, and the published Rust crates always share one version: they are a changesets `fixed` group, and `packages/cli/script/version.ts` + `packages/client/script/version.ts` synchronize Cargo and the SDK's `version.ts`.
- `docs/protocol.md` is the source of truth for the wire protocol and on-disk layout. Protocol changes must update the spec, `spec/vectors`, and both clients.
- Rust checks: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
- Rust uses the `ring` crypto provider everywhere; do not add dependencies that pull in `aws-lc-rs`, since it complicates cross-compiling.

## Hosted / Self-Hosted Service

- The relay service is one Rust binary, `crates/shuvtunnel-server` (`Dockerfile`, `fly.toml`, or static MUSL binary, storage in MySQL 8 through `DATABASE_URL`). `docs/server.md` describes it.
- It is not published to crates.io and keeps its own version (`publish = false`), outside the release group.
- Keep runtime-neutral schemas, bridge framing, and HTTP contracts in `packages/protocol`; the server reuses the Rust wire types in `crates/shuvtunnel/src/protocol`.
- The HTTP API must answer exactly as `crates/shuvtunnel-server/tests/fixtures/worker-contract.json` records (paths, status codes, bodies, key order); installed clients depend on it.
- Never terminate tenant TLS in the server: only the API domain is terminated there, everything else is routed by SNI and passed through.
- Storage (`crates/shuvtunnel-server/src/store.rs`) must stay Vitess/MySQL-8 compatible: every table has a primary key, no foreign keys, triggers or stored procedures, schema changes are idempotent `CREATE TABLE IF NOT EXISTS` migrations behind `SCHEMA_VERSION`, and nothing assumes a single writer (revisions on tunnel rows, conditional updates for alarms, leases on jobs).
- Server integration tests need MySQL 8: set `TEST_DATABASE_URL` (see `docs/server.md`); without it they skip.
- DNS-01 challenges go through Cloudflare or `DNS_HOOK` in `crates/shuvtunnel-server/src/dns.rs`.
- `packages/website` is built with plain Vite (`bun run ready`, output `dist/website`) and served by the server.

## Fork Boundary

- This is ShuvTunnel, a fork of anomalyco/opentunnel. `FORK.md` is the identity contract.
- Adopt upstream behavior without backward-compatibility layers; existing tunnels are test data.
- Run `bun run check:fork` after upstream merges or rename work; `bun run ready` includes it.

## Rules and what enforces them

| Rule | Enforced by |
| --- | --- |
| Fork identity only: no upstream names outside the FORK.md exceptions, including in cherry-picked files such as changesets. | `bun run check:fork` (in `bun run ready`, CI `check` job) |
| The Cargo workspace version equals `packages/cli` and both published crate entries in `Cargo.lock`. | `bun run check:fork` |
| Versions come from their manifest, never a hand-copied string: Rust uses `env!("CARGO_PKG_VERSION")`; the SDK's `src/effect/version.ts` is generated from its `package.json` by `bun run version`. | SDK test `attaches with the published package version`; publish scripts refuse stale workspace versions |
| Wire messages, routes, names and frames match `spec/vectors` in both clients. | `packages/protocol/test/vectors.test.ts`, `crates/shuvtunnel/tests/vectors.rs` |
| Effect code follows the pinned `effect` source in `node_modules`. | Nothing; judgment |
