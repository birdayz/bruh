# Build a release and install it as <root>/bin/bruh (default ~/bin/bruh), then
# replace the bundled skills in <root>/.bruh/skills whole (install-skills):
# local edits to an installed copy of a bundled skill are lost.
#
# Safe while bruh is running: cargo puts a new file in place instead of writing
# into the old one, so there is no "text file busy". Running sessions keep the
# old binary; restart them to pick up the new one. `--no-track` keeps cargo's
# .crates.toml bookkeeping out of the root; `--target-dir` reuses this
# workspace's release build cache.
install root=env_var("HOME"):
    cargo install --locked --force --no-track --path crates/cli --root "{{root}}" --target-dir target
    install -m 0755 crates/sandbox-cli/scripts/bruh-sandbox "{{root}}/bin/bruh-sandbox"
    just install-skills "{{root}}"

# Terminal-Bench: rebuild the static bruh the harness uploads into each task
# container, then run a suite from bench/tbench.toml (default `core`) on its
# arms. Extra arguments go to `bench/tbench.py run`: `just bench smoke`,
# `just bench core --arms bruh,bruh-script -k 3`. See bench/README.md.
[positional-arguments]
bench suite="core" *args:
    ./bench/build.sh
    uv run bench/tbench.py run "$@"

# The bench's own unit tests, with the Harbor its adapter tests need (without
# Harbor they skip). Offline once Harbor is in uv's cache.
bench-test:
    uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_providers bench.test_compare_arms bench.test_hlb_score bench.test_hlb_verdict bench.test_opencode bench.test_tbench bench.hillclimb.test_compaction_metrics

# Copy the bundled skills to <root>/.bruh/skills, replacing earlier copies whole.
install-skills root=env_var("HOME"):
    #!/usr/bin/env sh
    set -eu
    mkdir -p "{{root}}/.bruh/skills"
    for src in skills/*/; do
        name=$(basename "$src")
        dst="{{root}}/.bruh/skills/$name"
        rm -rf "$dst.new"
        cp -R "$src" "$dst.new"
        rm -rf "$dst"
        mv "$dst.new" "$dst"
    done

# Vendor Node's JavaScript library (lib/ and the deps it bundles as
# internal/deps) at a release tag into crates/script/node, replacing the
# previous copy whole. The script runtime runs it on QuickJS (RFC 0024).
vendor-node version="v26.12.1":
    #!/usr/bin/env sh
    set -eu
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    git clone -q --depth 1 --branch "{{version}}" https://github.com/nodejs/node.git "$tmp/node"
    dst=crates/script/node
    rm -rf "$dst.new"
    mkdir -p "$dst.new/lib/internal/deps/minimatch" "$dst.new/lib/internal/deps/undici"
    cp -R "$tmp/node/lib/." "$dst.new/lib/"
    cp "$tmp/node/deps/minimatch/index.js" "$dst.new/lib/internal/deps/minimatch/index.js"
    # Web globals (MessageEvent, Headers, ...) and MessagePort events load it.
    cp "$tmp/node/deps/undici/undici.js" "$dst.new/lib/internal/deps/undici/undici.js"
    # assert.ok quotes the failing expression with acorn's tokenizer.
    mkdir -p "$dst.new/lib/internal/deps/acorn/acorn/dist" "$dst.new/lib/internal/deps/acorn/acorn-walk/dist"
    cp "$tmp/node/deps/acorn/acorn/dist/acorn.js" "$dst.new/lib/internal/deps/acorn/acorn/dist/acorn.js"
    cp "$tmp/node/deps/acorn/acorn-walk/dist/walk.js" "$dst.new/lib/internal/deps/acorn/acorn-walk/dist/walk.js"
    cp "$tmp/node/LICENSE" "$dst.new/LICENSE"
    echo "{{version}}" > "$dst.new/VERSION"
    # Node's own tests for the modules RFC 0024 covers, with test/common and the
    # fixtures they read; `just node-test-suite` runs them.
    src="$tmp/node/test"
    mkdir -p "$dst.new/test/parallel" "$dst.new/test/fixtures/wpt/url"
    cp -R "$src/common" "$dst.new/test/common"
    find "$src/fixtures" -maxdepth 1 -type f -exec cp {} "$dst.new/test/fixtures/" \;
    for dir in copy cycles dotenv nested-index node_modules process process-timeout syntax \
        uncaught-exceptions warning_node_modules; do
        cp -R "$src/fixtures/$dir" "$dst.new/test/fixtures/$dir"
    done
    cp "$src/fixtures/wpt/LICENSE.md" "$dst.new/test/fixtures/wpt/"
    cp -R "$src/fixtures/wpt/url/resources" "$dst.new/test/fixtures/wpt/url/resources"
    for pattern in test-path test-buffer- test-string-decoder test-events- test-event-emitter- \
        test-util test-assert test-fs- test-child-process- test-stream test-readline test-timers \
        test-os test-url test-whatwg-url test-process-; do
        find "$src/parallel" -maxdepth 1 -type f -name "$pattern*" -exec cp {} "$dst.new/test/parallel/" \;
    done
    rm -rf "$dst"
    mv "$dst.new" "$dst"

# Run Node's vendored tests (crates/script/node/test) against the script
# runtime and compare with crates/script/node/expectations.txt. A test whose
# outcome differs from its expectation fails the run. `filter` selects tests
# by substring of the file name.
node-test-suite filter="":
    NODE_CONFORMANCE_FILTER="{{filter}}" \
        cargo test -p bruh-script --lib realm::conformance::node_conformance -- --ignored --exact --nocapture

# As node-test-suite, but record this run's outcomes in expectations.txt.
node-test-suite-update filter="":
    NODE_CONFORMANCE_FILTER="{{filter}}" NODE_CONFORMANCE_UPDATE=1 \
        cargo test -p bruh-script --lib realm::conformance::node_conformance -- --ignored --exact --nocapture

# Record what real Node prints for each conformance snippet
# (crates/script/conformance/*.mjs -> *.out); the script crate's tests run the
# same snippets in bruh's runtime and compare. Needs the node release in
# crates/script/node/VERSION, as `node` on PATH or the binary given.
node-conformance-record node="node":
    #!/usr/bin/env sh
    set -eu
    node=$(command -v "{{node}}")
    want=$(cat crates/script/node/VERSION)
    have=$("$node" --version)
    [ "$want" = "$have" ] || { echo "node $have on PATH, conformance needs $want" >&2; exit 1; }
    for js in crates/script/conformance/*.mjs; do
        out="${js%.mjs}.out"
        status=0
        (cd crates/script/conformance && "$node" "$(basename "$js")") > "$out.tmp" 2>/dev/null || status=$?
        echo "[exit $status]" >> "$out.tmp"
        mv "$out.tmp" "$out"
    done

# The web frontend's Connect protocol, server and browser; see buf.gen.web.yaml.
web-proto:
    PATH="$HOME/.cargo/bin:$PATH" crates/web/ui/node_modules/.bin/buf format -w --path proto/bruh/web
    crates/web/ui/node_modules/.bin/buf lint --path proto/bruh/web
    PATH="$HOME/.cargo/bin:$PATH" crates/web/ui/node_modules/.bin/buf generate --template buf.gen.web.yaml --path proto/bruh/web

# The sandbox host and guest API (RFC 0026); see buf.gen.sandbox.yaml.
sandbox-proto:
    PATH="$HOME/.cargo/bin:$PATH" crates/web/ui/node_modules/.bin/buf format -w --path proto/bruh/sandbox
    crates/web/ui/node_modules/.bin/buf lint --path proto/bruh/sandbox
    PATH="$HOME/.cargo/bin:$PATH" crates/web/ui/node_modules/.bin/buf generate --template buf.gen.sandbox.yaml --path proto/bruh/sandbox

# Build and install the sandbox host (hostd, static guestd, systemd unit; as
# root via sudo) and ~/bin/bruh (`bruh sandbox`, with a legacy launcher).
# Creates /etc/bruh/sandbox-hostd.json
# only if absent; never starts or restarts the service.
sandbox-install:
    crates/sandbox-hostd/scripts/install.sh

# Fails when the checked-in generated code differs from what the proto produces.
sandbox-proto-check:
    #!/usr/bin/env bash
    set -euo pipefail
    buf=crates/web/ui/node_modules/.bin/buf
    PATH="$HOME/.cargo/bin:$PATH" "$buf" format --diff --exit-code --path proto/bruh/sandbox
    "$buf" lint --path proto/bruh/sandbox
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    PATH="$HOME/.cargo/bin:$PATH" "$buf" generate --template buf.gen.sandbox.yaml --path proto/bruh/sandbox --output "$tmp"
    diff -ru crates/sandbox-api/src/gen "$tmp/crates/sandbox-api/src/gen"

sandbox-image context="default":
    docker --context "{{context}}" build -f crates/sandbox-guestd/Dockerfile -t bruh-sandbox:dev .

# Build the ordinary base first with sandbox-image. No daemon starts at build time.
sandbox-dind-image context="default":
    docker --context "{{context}}" build -f crates/compute-docker/dind/Dockerfile -t bruh-sandbox-dind:dev .

# Opt-in live DinD snapshot exercise (privileged; disposable resources only).
dind-snapshot-smoke context="default":
    cargo run -p bruh-compute-docker --example dind_snapshot_smoke -- "{{context}}"

# Opt-in live exercise; not part of the offline test suite.
compute-smoke context="default" filesystem="volume":
    cargo run -p bruh-compute-docker --example docker_smoke -- "{{context}}" "{{filesystem}}"
