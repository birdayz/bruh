// Refresh the static distribution notice from locked, already-cached sources.
// This maintenance command never downloads packages or runs package scripts.
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../../../", import.meta.url));
const ui = join(root, "crates/web/ui");
const cargoHome = process.env.CARGO_HOME || join(homedir(), ".cargo");
const check = process.argv.includes("--check");
const legalName = /^(?:licen[cs]e|notice|copying|copyright|ofl|patents|unlicense)(?:[._-].*)?$/i;
const digest = (file) => createHash("sha256").update(readFileSync(file)).digest("hex");
const text = (file) => readFileSync(file, "utf8").replaceAll("\r\n", "\n").trim();
const manifestValue = (source, key) => source.match(new RegExp(`^${key}\\s*=\\s*"([^"]+)"`, "m"))?.[1];
const notices = new Map();
const components = [];
const inputFiles = new Set([fileURLToPath(import.meta.url), join(root, "crates/script/node/VERSION")]);

function legalFiles(directory, depth = 0, licenseDirectory = false) {
  const files = [];
  for (const entry of readdirSync(directory, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name, "en"))) {
    const file = join(directory, entry.name);
    if (entry.isFile() && (licenseDirectory || legalName.test(entry.name))) files.push(file);
    if (entry.isDirectory() && ![".git", "node_modules", "tests", "test", "testcases", "benches", "examples"].includes(entry.name)) {
      const legalDirectory = licenseDirectory || /^licen[cs]es$/i.test(entry.name);
      if (depth < 4 || legalDirectory) files.push(...legalFiles(file, depth + 1, legalDirectory));
    }
  }
  return files;
}

function addNotice(file, provenance) {
  if (!relative(root, file).startsWith("..")) inputFiles.add(file);
  const body = text(file);
  if (!body || body.includes("\0")) throw new Error(`Invalid legal text: ${file}`);
  let notice = notices.get(body);
  if (!notice) {
    notice = { id: notices.size + 1, body, sources: new Set() };
    notices.set(body, notice);
  }
  notice.sources.add(provenance);
  return notice.id;
}

function addComponent(name, license, sources) {
  if (!sources.length) throw new Error(`Missing full legal text for ${name}; recover its exact upstream notice before release.`);
  const ids = new Set(sources.map(({ file, provenance }) => addNotice(file, provenance)));
  components.push({ name, license, ids: [...ids].sort((a, b) => a - b) });
}

function replacements(directory) {
  const mapFile = join(directory, "map.json");
  if (!existsSync(mapFile)) throw new Error(`Missing upstream provenance map: ${mapFile}`);
  inputFiles.add(mapFile);
  return Object.fromEntries(Object.entries(JSON.parse(readFileSync(mapFile, "utf8"))).map(([name, files]) => [name,
    files.map(({ file, url }) => ({ file: join(directory, file), provenance: url })),
  ]));
}

const rustOverrides = replacements(join(ui, "licenses/rust-upstream"));
const uiOverrides = replacements(join(ui, "licenses/upstream"));
const cargoLock = readFileSync(join(root, "Cargo.lock"), "utf8");
const registryRoots = readdirSync(join(cargoHome, "registry/src")).map((directory) => join(cargoHome, "registry/src", directory));
const packages = cargoLock.split("[[package]]").slice(1).map((block) => ({
  name: manifestValue(block, "name"), version: manifestValue(block, "version"), source: manifestValue(block, "source"),
}));

for (const pkg of packages.filter((pkg) => pkg.source?.startsWith("registry+"))) {
  const name = `${pkg.name}@${pkg.version}`;
  const directory = registryRoots.map((registry) => join(registry, `${pkg.name}-${pkg.version}`)).find(existsSync);
  if (!directory) throw new Error(`Missing cached Rust package ${name}; no network fallback is allowed.`);
  const manifest = readFileSync(join(directory, "Cargo.toml"), "utf8");
  const sources = legalFiles(directory).map((file) => ({ file, provenance: `Rust crate ${name}: ${relative(directory, file)}` }));
  sources.push(...(rustOverrides[name] || []));
  const declared = manifestValue(manifest, "license") || manifestValue(manifest, "license-file") || "See included legal text";
  addComponent(`Rust: ${name}`, declared, sources);
}

// Pinned git dependencies: [repository, checkout prefix, revision, license].
const gitProjects = [
  ["https://github.com/openai/codex", "codex-", "0c329ad2c9d5a2592128a1d536c66e16f9397e46", "Apache-2.0"],
  ["https://github.com/openai-oss-forks/tokio-tungstenite", "tokio-tungstenite-", "0e5b2d73aa18dd9f0a50ee9ff199d5aef7594186", "MIT"],
  ["https://github.com/openai-oss-forks/tungstenite-rs", "tungstenite-rs-", "4fffad30fe373adbdcffab9545e9e9bf4f2fc19f", "MIT OR Apache-2.0"],
];
for (const [repository, prefix, revision, license] of gitProjects) {
  const checkouts = join(cargoHome, "git/checkouts");
  const cache = readdirSync(checkouts).find((directory) => directory.startsWith(prefix));
  if (!cache) throw new Error(`Missing cached git source ${repository}`);
  const checkout = readdirSync(join(checkouts, cache)).find((directory) => revision.startsWith(directory));
  if (!checkout) throw new Error(`Missing pinned git checkout ${repository}@${revision}`);
  const directory = join(checkouts, cache, checkout);
  const sources = readdirSync(directory).filter((file) => legalName.test(file)).map((file) => ({
    file: join(directory, file), provenance: `${repository}/blob/${revision}/${file}`,
  }));
  for (const pkg of packages.filter((pkg) => pkg.source?.startsWith(`git+${repository}?`))) {
    addComponent(`Rust git: ${pkg.name}@${revision}`, license, [...sources, ...(rustOverrides[`${pkg.name}@${pkg.version}`] || [])]);
  }
}
for (const pkg of packages.filter((pkg) => pkg.source?.startsWith("git+") && !gitProjects.some(([repository]) => pkg.source.startsWith(`git+${repository}?`)))) {
  throw new Error(`Unreviewed git dependency ${pkg.name}: ${pkg.source}`);
}

const npmLock = JSON.parse(readFileSync(join(ui, "package-lock.json"), "utf8"));
for (const [key, pkg] of Object.entries(npmLock.packages)) {
  if (!key || pkg.dev) continue;
  const directory = join(ui, key);
  const manifest = JSON.parse(readFileSync(join(directory, "package.json"), "utf8"));
  const name = `${manifest.name}@${pkg.version}`;
  if (manifest.version !== pkg.version) throw new Error(`Installed npm version differs from lock: ${name}`);
  const sources = legalFiles(directory).map((file) => ({ file, provenance: `npm package ${name}: ${relative(directory, file)}` }));
  sources.push(...(uiOverrides[name] || []));
  addComponent(`UI npm: ${name}`, pkg.license || manifest.license || "See included legal text", sources);
}

for (const [name, license, file] of [
  ["rquickjs-sys 0.14.0 Rust/build wrapper", "MIT", "third_party/rquickjs-sys/LICENSE"],
  ["QuickJS-ng 0.16.2, locally patched", "MIT", "third_party/rquickjs-sys/quickjs/LICENSE"],
  [`Node.js ${text(join(root, "crates/script/node/VERSION"))} library and test fixtures`, "See upstream combined license", "crates/script/node/LICENSE"],
  ["Node.js WPT URL fixtures", "BSD-3-Clause", "crates/script/node/test/fixtures/wpt/LICENSE.md"],
  ["AI Elements 6a9d5b1822ffb10bba4bd97175f01edd7d8651cd", "Apache-2.0", "crates/web/ui/AI-ELEMENTS-LICENSE"],
  ["Geist font 5.3.0", "OFL-1.1", "crates/web/ui/licenses/GEIST.txt"],
  ["Newsreader font 5.3.0", "OFL-1.1", "crates/web/ui/licenses/NEWSREADER.txt"],
  ["KaTeX 0.16.47 fonts", "OFL-1.1", "crates/web/ui/licenses/KATEX-FONTS.txt"],
  ["models.dev provider logos 47bca0693e957d595bd28feae9bf70edc19d1896", "MIT", "crates/web/ui/licenses/MODELS-DEV-LOGOS.txt"],
  ["Substrate protobuf projections f69f41d36fccd9ac5535b320696381ac83b9089e, Copyright 2026 Google LLC", "Apache-2.0", "crates/compute-substrate/fixtures/LICENSE-APACHE-2.0"],
  ["OpenCode 2.2.3 prompt-free context probe (Claude Agent SDK bridge)", "MIT", "crates/claude-code-sdk/NOTICE"],
]) addComponent(`Vendored/adapted: ${name}`, license, [{ file: join(root, file), provenance: file }]);

for (const [name, files] of Object.entries(uiOverrides).filter(([name]) => name.startsWith("vendored:"))) {
  addComponent(name, "See included legal text", files);
}

const intro = `# Third-party notices

Bruh's original code is MIT licensed under the root LICENSE. That grant does not
replace the copyrights, licenses, reserved font names, or notices below.
This is the maintained static distribution notice consumed by the CLI and web
frontend. The public/licenses and dist/licenses copies are generated mirrors,
not separately edited sources. To refresh it from locked, already-cached sources,
run \`node crates/web/ui/licenses/collect-notices.mjs\`; \`--check\` verifies the
snapshot and mirrors without writing or accessing the network. See
\`crates/web/ui/licenses/README.md\` for provenance and maintenance details.

## Scope and dependency snapshot

The inventory includes every registry and pinned git entry in Cargo.lock and
every non-development entry in the UI package-lock.json. It deliberately
includes target-specific, optional and build-time Rust packages; an entry is
not a claim that every build links that component. UI runtime packages are also
conservatively included before tree shaking. Package-declared license
expressions are recorded unchanged, and identical legal texts are shared by
reference. Alternative license texts are preserved without asserting that all
alternatives apply simultaneously. No dependency license changes bruh's own
license or grants rights in a separately operated service. Manifest metadata is
not a substitute for per-file terms.

<!-- cargo-lock-sha256: ${digest(join(root, "Cargo.lock"))} -->
<!-- ui-lock-sha256: ${digest(join(ui, "package-lock.json"))} -->
${[...inputFiles].sort().map((file) => `<!-- notice-source-sha256: ${relative(root, file)} ${digest(file)} -->`).join("\n")}

## Copied and adapted source provenance

- AI Elements is Apache-2.0 at upstream revision
  6a9d5b1822ffb10bba4bd97175f01edd7d8651cd, not MIT. Its original Vercel
  copyright/license header and the complete Apache terms are included below.
  Transitive shadcn/ui source is separately MIT licensed. Local changes are
  recorded in the UI's UPSTREAM.md and git history.
- The rquickjs wrapper notice is from rquickjs 0.14.0 at
  d7ef5eeae702fea24c03643064de454f1c1dd4b0, the exact source commit also recorded
  by rquickjs-sys 0.14.0. The wrapper's MIT notice is separate from QuickJS-ng's
  engine notice. Engine modifications are described in
  third_party/rquickjs-sys/PATCHES.md and marked in the source.
- Node's complete combined upstream license accompanies its v26.12.1 library;
  the copied WPT URL fixtures additionally retain their BSD notice. The
  vendor-node recipe preserves these source notices.
- Substrate's read/create/delete protobuf projections and synthetic fixtures
  adapt the Apache-2.0 Google LLC schema at
  f69f41d36fccd9ac5535b320696381ac83b9089e. Their copyright/modification notices
  remain in crates/compute-substrate/src/{wire,resources,egress}.rs.
- The Claude Agent SDK bridge's context-window discovery in
  crates/claude-code-sdk/bridge is adapted from OpenCode 2.2.3 at
  082ac6281fd395c2d0c17fd3c38214db2f89621f (MIT). The Agent SDK itself is
  proprietary, is not part of bruh, and is downloaded from npm only by the
  explicit setup action.
- Geist, Newsreader, and KaTeX fonts retain their own OFL-1.1 copyright and
  reserved-name statements below. KaTeX's JavaScript MIT grant does not replace
  the fonts' terms.

## Upstream provenance limits

Some published packages omit their repository's full legal file. Supplemental
texts below are anchored to exact cached source revisions where recoverable;
other exceptions are documented in the checked-in upstream provenance maps.
escape-simd 0.1.0 and json-escape-simd 3.1.2 were published without legal
files; their MIT license, Apache-2.0 text and sonic-rs attribution NOTICE are
taken from the upstream commit that added them for these sources. The
react-remove-scroll-bar 2.3.8 notice is the project's exact historical public
MIT license; correspondence to its inaccessible npm gitHead cannot be verified.
The copied shadcn components were installed from a live registry, so the CLI's
pinned MIT license does not establish an immutable source revision for every
registry response. These limitations are not claims of additional permission.

## Service terms

Using a model provider's service through bruh is subject to that provider's
terms, and complying with them is the user's responsibility.

## Component index

The referenced notice numbers identify full legal text, not just SPDX labels.

| Component | Declared license | Notice text |
| --- | --- | --- |
`;
const escape = (value) => String(value).replaceAll("|", "\\|").replaceAll("\n", " ");
let output = intro + components.map((component) => `| ${escape(component.name)} | ${escape(component.license)} | ${component.ids.map((id) => `[${id}](#notice-${id})`).join(", ")} |`).join("\n");
output += "\n\n## Full license and notice texts\n\n";
for (const notice of notices.values()) {
  output += `### Notice ${notice.id}\n\nSources:\n${[...notice.sources].map((source) => `- ${source}`).join("\n")}\n\n\`\`\`\`\`text\n${notice.body}\n\`\`\`\`\`\n\n`;
}
const outputs = [
  [join(root, "THIRD_PARTY_NOTICES.md"), output],
  [join(ui, "public/licenses/third-party-notices.txt"), output],
  [join(ui, "dist/licenses/third-party-notices.txt"), output],
  [join(ui, "public/licenses/bruh-MIT.txt"), readFileSync(join(root, "LICENSE"), "utf8")],
  [join(ui, "dist/licenses/bruh-MIT.txt"), readFileSync(join(root, "LICENSE"), "utf8")],
];
for (const [file, content] of outputs) {
  if (existsSync(file) && readFileSync(file, "utf8") === content) continue;
  if (check) throw new Error(`Stale or missing distribution notice: ${relative(root, file)}`);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, content);
}
console.log(`${check ? "Verified" : "Collected"} ${components.length} components, ${notices.size} distinct legal texts (${Buffer.byteLength(output)} bytes); no network access.`);
