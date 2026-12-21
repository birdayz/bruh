# Fixtures

Real files, copied unchanged unless noted. Licenses of the third-party files apply to them.

| file | source | license |
|---|---|---|
| edit.rs | bruh `crates/core/src/tools/edit.rs` (main, 13574ff3) | MIT (this repo) |
| bootstrap.js | bruh `crates/script/src/bootstrap.js` | MIT |
| friction_run.py | bruh `evals/script-friction/run.py` | MIT |
| justfile | bruh `justfile` | MIT |
| pages.yml | bruh `.github/workflows/pages.yml` | MIT |
| context.md | bruh `docs/specs/context.md` | MIT |
| diff-view.tsx | bruh `crates/web/ui/src/components/diff-view.tsx` | MIT |
| requests_sessions.py | psf/requests 2.34.2 `src/requests/sessions.py` | Apache-2.0 |
| cobra_command.go, cobra_args.go | spf13/cobra v1.9.1 | Apache-2.0 |
| segmentio.Makefile | segmentio/encoding v0.5.4 `Makefile` | MIT |
| prometheus-kubernetes.yml | prometheus `documentation/examples/prometheus-kubernetes.yml` (grafana/mimir-prometheus fork) | Apache-2.0 |
| gradlew.bat | Gradle wrapper (via grafana-foundation-sdk examples), CRLF | Apache-2.0 |
| messages_de.yml | written for this eval: German/Japanese strings, typographic quotes, en dash, ellipsis, emoji | MIT |

Derived (regenerate with `python3 fixtures/derive.py`):

- `cobra_args_crlf.go`: `cobra_args.go` with CRLF line endings.
- `friction_trailing.py`: `friction_run.py` with trailing whitespace on eight lines.
