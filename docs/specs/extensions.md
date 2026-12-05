# Statically linked CLI extensions

`bruh-cli` is the composition layer. Its public binary calls
`bruh_cli::run(bruh_cli::Extensions::default())`. A separate Rust binary can
create the same `Extensions`, register additional provider kinds, and call the
same entry point. This is trusted Rust running in the process, not dynamic
loading, a sandbox, or an ABI. The entry point owns command-line parsing, the
runtime, and process-wide resources. It clears inherited credentials from the
process environment before starting the runtime so child processes do not
inherit them. Because environment mutation is not safe with concurrent native
environment access, `run` is an unsafe startup entry point. Call it once from a
single-threaded binary's main, before starting any threads or Tokio runtime;
registration before that point must not start threads. Registration has no
effect on a separately running stock binary. Install or restart the extended binary itself to change
the kinds present in the daemon. An attached terminal uses the daemon's
instance catalog, not its own compiled kinds.

## Provider kinds

A kind registration supplies an identifier using the provider type grammar,
a Serde settings type, a synchronous per-instance factory, an explicit opt-in
to an implicit `default` instance, and optional async login and logout hooks.
Built-in kinds use that same registration interface and opt in to implicit
defaults. Registering an invalid or duplicate name (including a built-in)
fails without replacing a registration. Registration is in-process; the
configuration file cannot install Rust code.

`bruh-config` validates the shared configuration shape and syntax without a
list of kinds. The CLI's startup registry checks membership and decodes each
`providers.<kind>.<name>` settings object into that kind's settings type.
Explicit null and the implicit default are decoded as an empty object. Only
omitting the entire kind enables its implicit default; a present map, even an
empty one, defines exactly the names in that map. A factory receives the exact
identity and must construct a provider with a matching `Provider::kind()`,
without checking readiness or doing network I/O. The CLI supplies the selected
instance name, so it cannot collide with a different registered instance by
returning a different ID. Invalid settings are reported with the config path
and do not silently select a different account.

Plain and interactive runs, review, and daemon/web startup use the same
registry. After construction, model catalogs, readiness, selection and other
operations use the ordinary [provider seam](provider.md), including in the
terminal attached to a daemon. Provider settings still require restart.
Benchmark adapters which run bruh select the extended executable and forward
an exact instance selector; where an adapter isolates credentials or the guest
configuration, its own allowlist or explicit credential channel remains in
force. It does not interpret provider settings or install provider code.

`bruh providers <kind>/<name> login|logout` resolves the same exact configured
or implicit instance; it calls that kind's hook with the identity and decoded
settings. The command does not require the instance to be ready (login can
make it ready). A missing hook reports the action as unsupported. Hooks own
their user interaction and persistence. They must not substitute settings from
another instance.
