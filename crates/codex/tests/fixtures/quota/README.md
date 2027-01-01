# Passive subscription quota fixtures

Protocol baseline: official OpenAI Codex revision
`0c329ad2c9d5a2592128a1d536c66e16f9397e46` (2026-10-12),
`backend-client/src/client/rate_limit_resets.rs`, backend OpenAPI models and
`app-server/tests/suite/v2/rate_limits.rs`. Fixtures are not plan guarantees.

* `passive-sanitized.json`: authorized passive `GET
  https://chatgpt.com/backend-api/wham/usage`, recorded 2026-10-14 UTC, HTTP 200,
  using the existing saved subscription authentication and account header. No
  Reserve opt-in, inference, login, scope expansion, credit purchase, redemption,
  grant or top-up was requested. Whitelist contains only `plan_type`,
  `rate_limit` and `additional_rate_limits`; account/user IDs, credit and spend
  metadata, upsells and all other fields were removed. The observed additional
  inventory was null. No source identifier or label needed substitution. Raw
  data is not checked in. Expected projection: one status-only unknown meter (allowed true,
  reached false), then one primary used fraction 0.94, duration 604800 seconds,
  absolute reset epoch 1792479187; no secondary meter. The percentage and
  timestamps are observations, not an entitlement policy. The whole response
  was only read for this explicitly authorized verification; automated tests
  use this sanitized fixture and dummy credentials exclusively.
* `public-test.json`: hand-transcribed structural subset of the pinned official
  app-server mock response in `app-server/tests/suite/v2/rate_limits.rs`,
  prepared 2026-10-14. This is **public test data**, not a live recording. It supplies a
  root pool and an additional `codex_other` pool. Expected fractions are 0.42,
  0.05 and 0.88, exact durations 3600, 86400 and 1800 seconds; parent flags
  belong only to the two status-only meters. Root and additional primary IDs
  are distinct. No exact model membership is established.

Other edge cases are synthetic JSON authored directly in provider-local tests;
expected normalized facts are independently specified, never computed from the
parser. Credit `unlimited` is not subscription unlimited. SDK/SSE/header quota
projections are intentionally not input sources. Missing/null inventory without
any pool is no-data; an explicit additional empty array establishes a known
empty inventory when no ordinary pool is reported. Null windows mean absence,
not zero consumption. Invalid individual facts remain unknown; malformed or
oversized inventory structure fails atomically.
