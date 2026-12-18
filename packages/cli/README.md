# ShuvTunnel CLI

The `shuvtunnel` CLI manages one tunnel identity and a set of subdomain routes
per profile, and runs a background service that keeps them connected. It is a
native binary written in Rust (`crates/shuvtunnel-cli`); this npm package is a
small launcher that runs the prebuilt binary for your platform.

These install channels require the fork release setup in [FORK.md](../../FORK.md#release-setup).
Before the native release is published, build with `cargo install --path crates/shuvtunnel-cli --locked`
from the repository root. npm 0.1.0 is the previous TypeScript CLI.

```bash
curl -fsSL https://shuv.zip/install | sh
brew install shuv1337/tap/shuvtunnel
yay -S shuvtunnel-bin
npm install -g shuvtunnel
cargo install shuvtunnel-cli
```

Prebuilt binaries are published for Linux and macOS on x64 and arm64.

## Commands

```bash
shuvtunnel route add 3000                       # <random>.<hostname> → 127.0.0.1:3000, brings the tunnel up
shuvtunnel route add 3000 --name api            # api.<hostname> instead of a random name
shuvtunnel route add 127.0.0.1:8080 --name @    # the hostname itself
shuvtunnel route add 3000 --proxy-protocol v2   # send a PROXY protocol header (v1 or v2) to the target
shuvtunnel route remove api
shuvtunnel route list
shuvtunnel status                        # tunnel, routes, and connection
shuvtunnel up                            # connect: create the tunnel if needed, start the service
shuvtunnel down                          # disconnect: stop the service
shuvtunnel serve                         # run in the foreground (containers, debugging)
shuvtunnel delete --yes                  # delete the tunnel for good, losing its hostname
```

Every command takes `--profile <name>` (or `SHUVTUNNEL_PROFILE`) and defaults to
the `default` profile. A profile is one tunnel, so one URL per device is the
norm; apps using `@shuvtunnel/client` add their own routes to the same tunnel.

Adding the same target again (or the same `--name`) with different options
updates that route; for example, `shuvtunnel route add 3000` after the line
above turns the PROXY protocol off again.

`--proxy-protocol` writes a PROXY protocol header with the visitor's address
and port before each connection's data, and leaves the data unchanged. Use it
only with a target configured to expect the header, listening on loopback; see
`docs/trust-boundary.md` in the repository.

## Background service

`up` (and `route add`) creates the tunnel if needed and starts the background
service. Where systemd (Linux) or launchd (macOS) is available, the service is
registered to start at login as `shuvtunnel-<profile>.service` or
`zip.shuv.<profile>`; elsewhere, such as in containers, it runs as a
plain background process until the next reboot. `down` stops it and removes
the registration.

The service reconnects with backoff, applies route edits (including hand
edits to the config file) within a few seconds, and picks up certificates the
server renews without dropping connections. Its log is shown by
`shuvtunnel status`.

## Corporate proxies / custom CAs

The connection to `shuv.zip` (API and bridge) trusts the bundled Mozilla
roots plus the OS trust store, so a TLS-inspecting proxy whose CA is installed
system-wide works without configuration. `SSL_CERT_FILE` and `SSL_CERT_DIR`
replace the OS store when set, as with OpenSSL.

For a CA that is not in the OS store, pass a PEM file with one or more
certificates:

```bash
shuvtunnel --ca-cert /path/to/proxy-ca.pem up
# or
SHUVTUNNEL_CA_CERT=/path/to/proxy-ca.pem shuvtunnel up
```

`up` and `route add` register the background service with that file, so it
keeps trusting the CA after a restart. `SSL_CERT_FILE` and `SSL_CERT_DIR` are
not passed to a systemd or launchd service; use `--ca-cert` for those. Visitor
traffic is unaffected: it is still decrypted only on your machine with the
tunnel's own certificate.

### HTTP proxies

The API calls and the bridge WebSocket go through the proxy the environment
names, chosen the same way for both: `HTTPS_PROXY` (the default API is
`https://`), `HTTP_PROXY` for an `http://` API, then `ALL_PROXY`, and nothing
for hosts in `NO_PROXY` (comma separated domains, which also cover their
subdomains, IP addresses or CIDR ranges, or `*`). Upper and lower case names
both work; a proxy URL without a scheme is taken as `http://`.

```bash
HTTPS_PROXY=http://user:pass@proxy.corp:3128 shuvtunnel up
```

`http://` and `https://` proxies are supported, with credentials in the URL
(sent as basic auth). A SOCKS proxy stops the tunnel with an error instead of
connecting around it.

A systemd or launchd service does not inherit your shell's variables. For
systemd, put them in `~/.config/environment.d/proxy.conf` (or run
`systemctl --user set-environment HTTPS_PROXY=…`); for launchd, run
`launchctl setenv HTTPS_PROXY …`. Then restart the service with
`shuvtunnel down && shuvtunnel up`.

## Files

Configuration is declarative, contains no credentials, and is safe to commit to
a dotfiles repository. The filename is the profile name:

```toml
# $XDG_CONFIG_HOME/shuvtunnel/default.toml
[routes]
api = "127.0.0.1:3000"
"@" = "127.0.0.1:8080"
db = { target = "127.0.0.1:4000", proxy_protocol = "v2" }
```

A route with options is a table with `target`; `proxy_protocol` (`"v1"` or
`"v2"`) is the only option. Routes without options are written as plain
strings. CLIs older than 0.5.0 cannot read the table form.

Generated identity and credentials are stored separately, readable only by
you, and must not be committed. This layout is shared with
`@shuvtunnel/client`:

```text
$XDG_DATA_HOME/shuvtunnel/<profile>/
  tunnel.json  token  private-key.pem  certificate.pem  chain.pem
  pending.json        (only while certificate verification is pending)
```

Runtime state:

```text
$XDG_STATE_HOME/shuvtunnel/<profile>/daemon.log
$XDG_STATE_HOME/shuvtunnel/<profile>/last-error.json
$XDG_RUNTIME_DIR/shuvtunnel/<profile>.sock   control socket
$XDG_RUNTIME_DIR/shuvtunnel/<profile>.lock   single-instance lock
```

Without XDG variables, the defaults are `~/.config`, `~/.local/share`, and
`~/.local/state`; without `XDG_RUNTIME_DIR`, the socket and lock live in a
per-user `shuvtunnel-<uid>` directory in the system temporary directory, which
the CLI refuses to use unless it is a 0700 directory owned by you.

Route names are the only secret in route URLs, so the profile config, the
service log (which records route names and visitor addresses), and their
directories are readable only by you (0600 files, 0700 directories). The CLI
tightens files created by older versions when it runs.

## Development

From the repository root, `bun run shuvtunnel -- info` runs the CLI with Cargo.

Releases follow the same pattern as other Anomaly CLIs: CI builds one binary
per platform into `dist/cli-<os>-<arch>/bin/shuvtunnel`, then:

- `script/publish.ts` publishes each `@shuvtunnel/cli-<os>-<arch>` package and
  the `shuvtunnel` launcher with those packages as `optionalDependencies`;
- `script/release.ts` creates the GitHub release with one tarball per platform
  and a `SHA256SUMS` file (the install script at
  `packages/website/public/install` verifies downloads against it);
- `.github/release/` packages and publishes the `shuvtunnel` and `shuvtunnel-cli`
  crates through crates.io trusted publishing;
- `.github/release/distribute.ts`, in a separate job that is the only one given
  the deploy keys, updates the formula in `shuv1337/homebrew-tap` (that
  repository's deploy key, `HOMEBREW_TAP_KEY`) and pushes the `shuvtunnel-bin`
  AUR package (`AUR_KEY`) with the release's checksums.

Steps without credentials are skipped.
