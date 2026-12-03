# Wire fixtures

`wire.json` is **synthetic**, encoded by protoc from the upstream schema at
`f69f41d36fccd9ac5535b320696381ac83b9089e`, not by bruh's Rust projection and not
recorded from a live server. It detects field-number/envelope drift independently
of our scripted lifecycle responses. No real credentials/resources are included.

Schema source: https://github.com/agent-substrate/substrate/blob/f69f41d36fccd9ac5535b320696381ac83b9089e/pkg/proto/ateapipb/ateapi.proto

SHA-256: `25788c46a64a52aa83985f04d92d82e6bece45eea6f4cccdf8d866a9cf6f2cd0`.
Upstream schema copyright 2026 Google LLC, Apache-2.0 (license included here).
`src/wire.rs`, `src/resources.rs`, and `src/egress.rs` contain adapted
read/create/delete-only projections; they omit fields and rename some fields
without changing their wire numbers. The sizing fixture also checks that template
copying preserves untouched protobuf fields; the web-policy fixture checks the
explicit HTTP and TLS-passthrough rules.

To regenerate manually, download that pinned schema to a temporary directory,
verify its digest, then (with the paths adjusted):

```sh
uv run --no-project --with grpcio-tools python -m grpc_tools.protoc \
  -I/tmp/substrate-schema --python_out=/tmp/substrate-protoc /tmp/substrate-schema/ateapi.proto
PYTHONPATH=/tmp/substrate-protoc uv run --no-project --with grpcio-tools \
  python crates/compute-substrate/fixtures/generate.py
```

Cargo tests consume only the checked-in hex fixtures; no downloads or protoc are
required. The separate scripted fixtures exercise errors, retries, reference
checks and pagination without claiming a live deployment has been validated.
