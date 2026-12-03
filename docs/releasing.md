# Preparing a public release

## Source and history are separate checks

A clean current tree does not remove private data from earlier commits. Private
data of any kind (for example session logs, personal documents, internal
hostnames, credentials or crash dumps) must not be present in the repository or
archive being published. Check every branch, tag and other advertised ref, not just main.
Do not push backup, original, stash or worktree refs with `--all` or `--mirror`.

When the original repository has private history or live worktrees, the simplest
publication boundary is a **new repository containing only a reviewed sanitized
snapshot**. Keep the original private. Export committed source with `git archive`,
not a recursive copy of the working directory; never include `.git`, local
credentials, session files, build caches or unreviewed untracked files. Initialize
and commit the exported snapshot in the new repository, then scan that exact
repository and its archives before configuring a public remote. This intentionally
does not preserve the original history.

Preserving history instead requires an owner-coordinated rewrite of every
publishable ref, followed by fresh clones and hosted-ref/cache cleanup. A new
commit deleting a sensitive file is not a history scrub. Do not rewrite branches
currently used by other worktrees or force-push as a side effect of ordinary
source cleanup. Keep recovery material outside the publication repository and
private; unreachable objects/reflogs in an old checkout are not secure deletion.

## Offline verification

Run the relevant checks against the exact sanitized source:

```sh
npm --prefix crates/web/ui test
npm --prefix crates/web/ui run build      # the embedded UI, before the Rust build
node crates/web/ui/licenses/collect-notices.mjs --check
cargo build --locked --offline
cargo test --locked --offline
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
./target/debug/bruh licenses | cmp - <(cat LICENSE; echo; cat THIRD_PARTY_NOTICES.md)   # the binary just built
```

The UI build uses already installed, locked dependencies; it does not authorize a
new dependency download. The Rust build embeds `crates/web/ui/dist`, so it must
come after the UI build, and the notice check must use the binary it produced,
not an older installed `bruh`.
Verify both the CLI notice output and embedded `/licenses/` assets. License-source
changes require an explicit offline regeneration of `THIRD_PARTY_NOTICES.md`.

Run a current Gitleaks release on both the snapshot and **all publishable Git
history**, with redacted reports stored outside the repository. Review every
finding rather than blanket-allowlisting fixtures or tests. Scan archives and
inspect binary artifacts separately: ordinary Git text scanning cannot clear a
core dump or arbitrary encoded process memory. GitHub issue/PR comments, Actions
logs/artifacts, releases and other hosted surfaces require their own review before
changing an existing private repository's visibility.

## Licensing and service boundaries

Bruh's own MIT grant is in `LICENSE`; vendored code, fonts, icons and dependencies
retain their own terms in `THIRD_PARTY_NOTICES.md`. The maintained notice source
and its offline checks are documented in `crates/web/ui/licenses/README.md`.
Preserve required copyright, permission and Apache NOTICE texts and provide
covered source where a dependency's license requires it.

The notice inventory conservatively includes optional/build/target-specific
packages. Resolve any incomplete upstream attribution explicitly identified by
the notice inventory.

Using a model provider's service through bruh is subject to that provider's
terms. See the provider READMEs for their measured behavior and limitations.
