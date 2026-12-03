# License and redistribution notices

Bruh's own code is MIT licensed under the root `LICENSE`. Vendored code and
compiled dependencies retain their own licenses; the root grant does not replace
those terms or cover a separately downloaded proprietary provider runtime.

`bruh licenses` prints the complete embedded project license and
`THIRD_PARTY_NOTICES.md`, then exits. It requires no configuration, credentials,
provider discovery, session storage or network access. Extra positional arguments
are rejected rather than treated as a model prompt. The command remains usable
when only the installed executable is copied to another machine.

The web frontend serves the same notices, plus font notices, from its embedded
`/licenses/` assets. The UI build refreshes those assets from the maintained source
files; checked-in `dist/` must be rebuilt when those sources change. Rust-only
builds never fetch upstream license files or npm dependencies.

Release preparation must review the exact dependency graph, preserve applicable
copyright, permission, Apache NOTICE and source-availability information, and
verify the actual executable and web assets intended for redistribution. A
license inventory or successful authentication is not evidence of permission to
use a third party's application identity, subscription or private service.
