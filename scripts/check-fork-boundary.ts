#!/usr/bin/env bun
// Enforces FORK.md across source, native packaging, Rust crates, and the built website/SDKs.
import { $ } from "bun";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const failures: string[] = [];
const read = (path: string) => readFileSync(join(root, path), "utf8");
const json = (path: string) => JSON.parse(read(path));
const toml = (path: string): any => Bun.TOML.parse(read(path));
const equal = (label: string, actual: unknown, expected: unknown) => {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) failures.push(`${label}: expected ${JSON.stringify(expected)}, found ${JSON.stringify(actual)}`);
};
const contains = (path: string, value: string) => {
  if (!read(path).includes(value)) failures.push(`${path}: missing ${JSON.stringify(value)}`);
};
const repository = "git+https://github.com/shuv1337/shuvtunnel.git";
equal("root name", json("package.json").name, "@shuvtunnel/root");
const cli = json("packages/cli/package.json");
equal("CLI name", cli.name, "shuvtunnel");
equal("CLI bin", cli.bin, { shuvtunnel: "./bin/shuvtunnel.cjs" });
equal("CLI repository", cli.repository?.url, repository);
for (const pkg of ["client", "protocol", "website"]) {
  const manifest = json(`packages/${pkg}/package.json`);
  equal(`${pkg} name`, manifest.name, `@shuvtunnel/${pkg}`);
  if (manifest.repository) equal(`${pkg} repository`, manifest.repository.url, repository);
  if (["client", "protocol"].includes(pkg)) {
    equal(`${pkg} public`, manifest.private ?? false, false);
    equal(`${pkg} version`, manifest.version, cli.version);
  }
}
for (const pkg of ["cli", "client", "protocol"]) equal(`${pkg} license`, json(`packages/${pkg}/package.json`).license, "MIT");
const cargo = toml("Cargo.toml");
equal("Cargo version", cargo.workspace.package.version, cli.version);
equal("Cargo repository", cargo.workspace.package.repository, "https://github.com/shuv1337/shuvtunnel");
for (const name of ["shuvtunnel", "shuvtunnel-cli"]) {
  equal(`${name} crate`, toml(`crates/${name}/Cargo.toml`).package.name, name);
  contains("Cargo.lock", `name = "${name}"\nversion = "${cli.version}"`);
}
const serverCargo = toml("crates/shuvtunnel-server/Cargo.toml");
equal("shuvtunnel-server crate", serverCargo.package.name, "shuvtunnel-server");
equal("shuvtunnel-server publish", serverCargo.package.publish, false);
equal("native binary", toml("crates/shuvtunnel-cli/Cargo.toml").bin[0].name, "shuvtunnel");
equal("Rust library dependency", toml("crates/shuvtunnel-cli/Cargo.toml").dependencies.shuvtunnel.version, cli.version);
contains("packages/cli/bin/shuvtunnel.cjs", '"@shuvtunnel/cli-"');
contains("packages/cli/script/publish.ts", 'bin: { shuvtunnel: "bin/shuvtunnel" }');
contains("packages/cli/script/release.ts", 'const repo = "shuv1337/shuvtunnel"');
contains(".github/release/distribute.ts", "shuv1337/homebrew-tap.git");
contains(".github/release/distribute.ts", "aur.archlinux.org/shuvtunnel-bin.git");
contains("packages/protocol/src/bridge-protocol.ts", 'WEBSOCKET_SUBPROTOCOL = "shuvtunnel"');
contains("crates/shuvtunnel/src/protocol/bridge.rs", '"shuvtunnel"');
contains("crates/shuvtunnel-server/src/http.rs", '"shuvtunnel"');
contains("crates/shuvtunnel-server/src/config.rs", 'env = "SHUVTUNNEL_DOMAIN"');
contains("crates/shuvtunnel-server/src/config.rs", 'default_value = "shuv.zip"');
contains("crates/shuvtunnel-server/src/config.rs", '"c3873d6934c4d42ed652225530ad9cd6"');
contains("packages/protocol/src/api/api.ts", 'HttpApi.make("shuvtunnel")');
contains("packages/client/src/effect/client.ts", '"https://shuv.zip"');
contains("crates/shuvtunnel/src/protocol/api.rs", '"https://shuv.zip"');
contains("packages/client/src/effect/storage.ts", '"shuvtunnel"');
contains("crates/shuvtunnel/src/paths.rs", '"shuvtunnel"');
contains("packages/website/src/wordmark.tsx", 'WORDMARK = "SHUVTUNNEL"');
contains(".github/workflows/release.yml", "github.repository == 'shuv1337/shuvtunnel' && vars.SHUVTUNNEL_NPM_PUBLISH == 'true'");
contains(".github/workflows/deploy.yml", "github.repository == 'shuv1337/shuvtunnel' && vars.SHUVTUNNEL_DEPLOY_SERVER == 'true'");
for (const path of ["FORK.md", "README.md", "packages/website/src/App.tsx"]) contains(path, "https://github.com/anomalyco/opentunnel");
contains("packages/cli/CHANGELOG.md", "aa5e197");
contains("packages/cli/CHANGELOG.md", "aac6b95");
contains("packages/website/src/App.tsx", 'className="fork-note"');
contains("packages/website/src/App.tsx", 'id="credits"');
contains("packages/website/src/App.tsx", '<a href={upstream} target="_blank" rel="noopener">opentunnel</a>');
contains("index.html", "slopfork of opentunnel.");

const retired = /open[-_ ]?tunnel|anomalyco/i;
const allowed: ReadonlyArray<readonly [RegExp, RegExp]> = [
  [/^FORK\.md$/, /./],
  [/^LICENSE$/, /^Copyright \(c\) 2026 opentunnel$/],
  [/^scripts\/check-fork-boundary\.ts$/, /./],
  [/^AGENTS\.md$/, /anomalyco\/opentunnel/],
  [/^README\.md$/, /anomalyco\/opentunnel/],
  [/^packages\/cli\/CHANGELOG\.md$/, /Open Tunnel CLI/],
  [/^index\.html$/, /slopfork of opentunnel\./],
  [/^packages\/website\/src\/App\.tsx$/, /"https:\/\/github\.com\/anomalyco\/opentunnel"|>opentunnel<\/a>/],
];
const paths = (await $`git ls-files -z --cached --others --exclude-standard`.cwd(root).text()).split("\0");
for (const path of new Set(paths.filter(path => path && existsSync(join(root, path))))) {
  const bytes = readFileSync(join(root, path));
  if (bytes.includes(0)) continue;
  bytes.toString("utf8").split("\n").forEach((line, i) => {
    if (retired.test(line) && !allowed.some(([file, pattern]) => file.test(path) && pattern.test(line))) {
      failures.push(`${path}:${i + 1}: retired identity: ${line.trim()}`);
    }
  });
}

if (process.argv.includes("--dist")) {
  const site = "dist/website/index.html";
  if (!existsSync(join(root, site))) failures.push(`${site}: missing; build the website first`);
  else {
    contains(site, "<title>shuvtunnel");
    contains(site, "slopfork of opentunnel.");
    if (retired.test(read(site).replaceAll("slopfork of opentunnel.", ""))) failures.push(`${site}: retired identity`);
  }
  for (const pkg of ["protocol", "client"]) {
    const distDir = `packages/${pkg}/dist`;
    if (!existsSync(join(root, distDir))) failures.push(`${distDir}: missing; build ${pkg} first`);
  }
  // Binary packaging is a separate CI job; validate generated packages when present.
  for (const path of new Bun.Glob("packages/cli/dist/*/package.json").scanSync({ cwd: root })) {
    const manifest = json(path);
    if (manifest.name !== "shuvtunnel" && !/^@shuvtunnel\/cli-(linux|darwin)-(x64|arm64)$/.test(manifest.name)) failures.push(`${path}: unexpected package name`);
    equal(`${path} version`, manifest.version, cli.version);
    if (retired.test(read(path))) failures.push(`${path}: retired identity`);
  }
}
if (failures.length) {
  console.error(`Fork boundary check failed (${failures.length}):\n${failures.join("\n")}`);
  process.exit(1);
}
console.log(`Fork boundary check passed${process.argv.includes("--dist") ? " (including dist)" : ""}.`);
