# Official Go SDK live-catalog contract

This is an **explicit developer interoperability check**, not an ordinary test
fixture replay and not a Google integration. It uses the unmodified official
[`github.com/modelcontextprotocol/go-sdk`](https://github.com/modelcontextprotocol/go-sdk)
**v1.7.0** from the standard Go module cache (`go env GOMODCACHE`).
The SDK is MIT licensed. `go.mod` pins that release; `go.sum` records the SDK
and its dependencies. No workstation-specific replacement, vendored code, or
synthetic implementation stands in for the SDK.

## Run without external network or accounts

From the repository root, with Go 1.25+ and the SDK's dependencies already in
the Go module cache:

```sh
(cd crates/mcp/tests/fixtures/official-go-sdk &&
  GOPROXY=off GOSUMDB=off go build -mod=readonly -o /tmp/bruh-official-go-sdk-contract .)
BRUH_MCP_GO_SDK_FIXTURE=/tmp/bruh-official-go-sdk-contract \
BRUH_MCP_CONTRACT_TRACE_DIR=/tmp/bruh-mcp-sdk-traces \
  cargo test -p bruh-mcp official_go_sdk -- --ignored --nocapture
```

`GOPROXY=off GOSUMDB=off` forbids dependency fetching/checksum network access.
The stdio checks use no sockets. The explicitly ignored HTTP checks bind only
`127.0.0.1` on an ephemeral port. There is no OAuth flow, account, credential,
Google API request, or external service. Ordinary `cargo test` neither builds
Go nor runs these checks nor opens these HTTP sockets.

## What is checked

The SDK starts with just `authenticate`. File gates (not client tool calls)
invoke the SDK's real `AddTool` and `RemoveTools` APIs. The SDK itself sends
`notifications/tools/list_changed` while the client is idle. Bruh publishes
`device_query`, successfully calls it, and then removes it from its registry.
There is one connection and exactly three `tools/list` requests, rather than
polling or reconnection. `trace.jsonl` records SDK receiving/sending middleware
observations and lifecycle results; `BRUH_MCP_CONTRACT_TRACE_DIR` preserves each
run's trace. All device data and results are deliberately synthetic.

`traces/*.jsonl` are actual observations from the four successful checks, not
hand-authored wire simulations. They were captured with the commands above
using Go `go1.27.1-X:nodwarf5` and rmcp 3.3.0. Each file records the exact SDK
middleware JSON output without sanitizing or rewriting. These are protocol
provenance records, not complete JSON-RPC packet captures or replay fixtures:
request envelopes and normal response payloads are not recorded by middleware.

Four ignored checks exercise two separate lifecycle contracts:

* **Production legacy stdio and Streamable HTTP:** actual `StdioConnector` or
  `HttpConnector`, configuration reconciliation, and the live bruh registry.
  The negotiated version is `2025-11-25`, no `subscriptions/listen` request is
  sent, and a pinned executor is fenced after configuration removes the server.
* **Modern low-level stdio and Streamable HTTP:** rmcp's explicit
  `ClientServiceExt::serve_with_lifecycle(Discover { ...2026-07-28 })`, followed
  by bruh's same `catalog::Handler` / `Refresh` and registry-source replacement.
  The fixture observes a real `subscriptions/listen` before initial discovery;
  both SDK pushes carry a non-null subscription ID. Only the small test tool
  executor and lifecycle selection differ from production. This verifies
  modern interoperability of the shared catalog implementation, **not** that
  production startup automatically migrates to modern discovery. The modern
  HTTP fixture explicitly enables the SDK's `StreamableHTTPOptions.Stateless`;
  `StreamableServerTransport.SupportsProtocolVersion` otherwise excludes 2026.
  The legacy HTTP fixture keeps the SDK's default stateful transport.

This distinction is required by the SDK: v1.7.0's `mcp/shared.go`
`negotiatedVersion` deliberately caps the deprecated `initialize` handshake at
`2025-11-25`. Asking it for `2026-07-28` via `initialize` cannot establish a
modern session. Its `Server.notifySessions` sends modern list-change events
only to active subscription IDs; a legacy bare-push simulation cannot verify
that contract. Production initialization and protocol preference remain
unchanged.

A retracted definition disappears from the next registry snapshot. Previously
pinned request executors are not given new per-tool revocation semantics;
server removal is the separate connection-revocation boundary checked here.
