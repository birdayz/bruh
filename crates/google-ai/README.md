# Google AI provider

Gemini through the Gemini Interactions API, in two provider types:

- `google-ai-ultra`: Gemini on the signed-in user's Google AI Ultra plan, through
  the per-user quota method `POST /v1beta/interactions:createPerUserQuota`.
  Requests spend the plan's daily per-model quota, not a Cloud project's.
- `gemini`: the standard `POST /v1beta/interactions` method with a Gemini API
  key, or with `api: generate_content` the classic streamed
  `POST /v1beta/models/{model}:streamGenerateContent?alt=sse`, for gateways
  that do not forward the Interactions API.

The seam both implement is specified in
[`docs/specs/provider.md`](../../docs/specs/provider.md). Behaviour follows
oh-my-pi's Google AI Ultra provider; the OAuth client, User-Agent and every
client header are bruh's own.

## Data use

Google AI Ultra requests follow the Gemini API Unpaid Services Terms: Google may
use prompts, code and responses to improve its products, and human reviewers may
read them. Do not use this provider for confidential code. The notice is printed
before the browser opens and again after sign-in
(<https://ai.google.dev/gemini-api/terms#unpaid-services>).

## Sign-in (`google-ai-ultra`)

```
bruh providers google-ai-ultra/default login
bruh providers google-ai-ultra/default logout
```

`login` is a loopback authorization-code flow with PKCE (RFC 8252, RFC 7636) on
`http://127.0.0.1:<OS-assigned port>/oauth2callback`, with scopes
`openid email profile https://www.googleapis.com/auth/generative-language.peruserquota`
and `access_type=offline`. It prints the URL and opens a browser; for a browser
on another machine, paste the final redirect URL (or the bare code) on stdin.
The terminal UI does not start this sign-in from the picker, because the data-use
notice must be shown before consent.

- **Client.** bruh's own Desktop OAuth client (`BRUH_CLIENT_ID` /
  `BRUH_CLIENT_SECRET` in `src/oauth.rs`, Google Cloud project `bruh-agent`).
  A Desktop client secret is public by design (RFC 8252 section 8.5). Forks must
  register their own client. `client_id` and `client_secret` settings override
  the built-in pair (both or neither).
- **DPoP (RFC 9449).** Each sign-in generates an ES256 (P-256) key. Google binds
  the refresh token to it, so the code exchange and every refresh carry a signed
  `dpop+jwt` proof (`htm`, `htu` without query, `jti`, `iat`, optional
  `nonce`; header `jwk` with exactly `kty`, `crv`, `x`, `y`; raw `r || s`
  signature). The code exchange uses the code's SHA-256 as `jti` and is never
  retried. A refresh answers `use_dpop_nonce` once and re-signs once on
  `invalid_dpop_proof` with the clock offset from Google's `Date` header. The
  latest `DPoP-Nonce` is stored with the credential, so the next refresh skips
  the challenge.
- **ID token.** Issuer, audience (the client id), expiry (60 s skew) and the
  sign-in `nonce` are checked; the immutable `sub` identifies the account.
- **Storage.** `~/.bruh/google-ai-ultra.json` (or `auth_path`), written
  atomically and owner-only (0600) like bruh's other OAuth credentials. It holds
  the access and refresh tokens, granted scope, account, the DPoP private key
  (base64url PKCS#8) and the latest nonce. The key never leaves that file.
- **Refresh.** Five minutes before expiry and once after a 401, under a process
  lock, in a task a cancelled turn cannot abort. `invalid_grant` and
  `unauthorized_client` end the grant: the credential is marked ended and
  readiness asks for a new sign-in. Other failures keep it and are retryable.
- **Plan off.** A grant without the plan scope (declined on the consent screen,
  or turned off later at <https://myaccount.google.com/connections>) stays signed
  in, and the provider reports itself off with that explanation.
- **Re-consent.** `prompt=consent` (with `login_hint` when the account is known)
  is sent only when needed: after a sign-in that came back without the plan scope
  or without a refresh token, or after Gemini refused a token for missing
  scopes. The request is kept beside the credential
  (`google-ai-ultra.reconsent.json`) and cleared by a complete sign-in.
- **Logout** revokes the refresh token at Google (no DPoP proof) and deletes the
  credential even when Google does not confirm; the failure then names the
  Google Account connections page.
- **Client disabled.** `disabled_client` / `invalid_client` from the token
  endpoint, `SERVICE_DISABLED` or "OAuth client is not authorized" from Gemini
  mean Google turned bruh's client off; the message says signing in again will
  not help.

API requests present the access token as `Authorization: Bearer` by default,
what an approved client sends on v1beta. The `api_auth` setting (`bearer` |
`dpop`) switches plan requests to DPoP-bound: `Authorization: DPoP <access token>`
and a `DPoP` proof for the exact request (`htm`, `htu` without query or fragment,
`ath` = base64url SHA-256 of the token, fresh `jti`, `iat`), signed with the
grant's key. A `use_dpop_nonce` challenge (`WWW-Authenticate` or body, with a
`DPoP-Nonce` header) is answered once; the API's latest nonce is kept in memory
for later requests, separate from the token endpoint's stored nonce. Measured
with bruh's not-yet-approved client: v1beta answers Bearer with 404 "Method not
found" and DPoP with 401 `CREDENTIALS_MISSING` (scheme not understood); v1alpha
answers Bearer with 403 `ACCESS_TOKEN_SCOPE_INSUFFICIENT` and DPoP with 403
`ACCESS_DENIED`.

## Models and effort

The per-user quota scope cannot list models, so the plan roster is fixed
(`src/catalog.rs`):

| Model | `thinking_level` values | Default |
| --- | --- | --- |
| `gemini-4-neon` (default) | low, medium, high, xhigh | high |
| `gemini-4-hydrogen` | low, medium, high, xhigh | high |
| `gemini-4-carbon` | low, medium, high | medium |
| `gemini-3.5-flash-lite` | minimal, low, medium, high | low |

Each has a 1,048,576-token window and 65,536 output tokens. Flash-Lite thinking
cannot be switched off. A turn without an effort sends the model's default;
an effort the model does not take fails before the request. With a thinking
level, `thinking_summaries: auto` is requested.

The `gemini` type lists models from `GET /models` (Gemini models supporting
`generateContent`); models outside the table above get no thinking level.
Summaries are off unless asked for, so such a model still asks for them when
the catalog marks it `thinking: true`; without that, no reasoning would ever
show. A model the catalog does not mark asks for none: `includeThoughts` is an
error on a model that does not think.

## Wire

Stateless: every request carries the whole history with `store: false`,
`stream: true`. History becomes ordered steps: `user_input`, `model_output`,
`thought` (this model's own signed thoughts, replayed verbatim before the call
or text they sign), `function_call` and `function_result` (text, or text plus
images). Another model's reasoning degrades to prose; a call with no signed
thought ahead of it in its turn carries `skip_thought_signature_validator`.
`ToolChoice::None` sends `tool_choice: none`. Tool schemas are projected onto
the subset Gemini declarations take (local `$ref` inlined, `const` to a
one-value enum, nullable type arrays, unsupported keywords dropped).

The SSE stream folds `step.start`/`step.delta`/`step.stop` events into
reasoning (with the signature as opaque data), text and tool calls.
`interaction.completed` is the terminal event: `completed` and
`requires_action` with at least one function call succeed, `incomplete` is an output-limit resample
([provider spec](../../docs/specs/provider.md)) when usage was measured, anything
else fails; a stream that ends without it is a retryable interruption. Usage
maps `total_input_tokens` (including cached), `total_cached_tokens`, and output
plus `total_thought_tokens`. Interactions stops reading at this event without
waiting for a peer close or processing later events.

### `api: generate_content`

Same history, as `contents`: `user` and `model` turns, consecutive parts of
one role merged, so a step's `functionResponse` parts (`{output}` or
`{error}`, matched by name and order; images follow as `inlineData` parts)
travel in one turn. Tools go as one `functionDeclarations` list with the same
schema projection; `ToolChoice::None` sends `functionCallingConfig.mode: NONE`;
a thinking level goes as `thinkingConfig { thinkingLevel, includeThoughts }`,
and a thinking model without one as `thinkingConfig { includeThoughts }`.

Both APIs keep an id supplied by the service. An identical call with the same
id, name and arguments in one response is a replay and is emitted only once.
The first usable signature is retained, including one supplied on the replay.
The same id with a different name or arguments fails the response. The
low-level Rust `Fold::finish` methods now return `Result<Vec<Item>>` so
direct callers can also observe a conflicting ID error. A call
without an id gets a minted one, `call_<nonce>_<n>`: `n` counts within the
response, and the nonce is taken once per response from the model, the clock
and a process-wide counter. So a minted id is unique within the conversation
however compaction shortened its history (provider § Tool call ids). It is
not reproducible, and need not be: a minted id is journaled once with its
call, and encode only maps ids that already exist.

A `thoughtSignature` sits on whichever part Gemini chose (thought, text or
function call); it stays on the item that part became and replays on the same
part. A signature-only part signs the part before it. This model's unsigned
thoughts are dropped on replay; the first call of a step without a signature
ahead of it carries the validator-skip sentinel.

Streamed text of one kind (`thought` or not) accumulates until a signature
closes it; calls arrive whole. Both APIs reject a missing or blank call name
and a present non-object argument value. Interactions argument deltas must
carry strings for an open function-call step. Interactions ignores repeated
starts on an already-open index. After a malformed call, both readers stop
folding output and allow up to one second for terminal accounting before
returning the malformed-call failure without replay. `finishReason` `STOP` succeeds, `MAX_TOKENS` is
an output-limit resample as for Interactions, any other reason fails, `promptFeedback.blockReason`
fails, and a stream without a finish reason is a retryable interruption. Usage
maps `promptTokenCount` (including cached), `cachedContentTokenCount`, and
`candidatesTokenCount` plus `thoughtsTokenCount`. Refusals are classified as
for Interactions. An empty `finishReason` is not terminal. A nonempty reason
freezes the response items. It ends the stream immediately when the event also
carries measured token counts. Otherwise, including when its usage metadata is
empty, the next event may supply usage alone, with an absolute one-second read
limit. EOF, timeout, or other trailing data cannot change the
stop reason or make the response retryable. On either API, only an ordinary
completed turn with measured usage and no answer or tool call is classified
as silent.

## Errors and quota

- 401 `CREDENTIALS_MISSING`: the endpoint did not recognise the
  `Authorization` scheme. Reported as such, naming `api_auth`; no refresh, no
  retry, and the sign-in stays.
- 404 "Method not found" on the plan method, or 403 `ACCESS_DENIED`
  "Permission denied on the service": Google has not approved bruh's client for
  the plan yet (the method is hidden from, or denied to, unlisted clients). One
  message, not retried; the sign-in stays.
- 403 "requires an active Google AI ... subscription": upgrade guidance with
  Google's link.
- 403 insufficient scopes: the plan-off message, and re-consent is requested.
- 403 permission propagation on first use: retried after 2, 4, 8, 15, 30 s.
- 429 daily cap: not retried; the message names the model's pool and its reset.
  A zero daily allowance reads as the model not being available on the plan.
- Other 429 (with advice up to 5 minutes), 408 and 5xx: retryable.
- 400 unsupported location: named as such.

The plan exposes no usage endpoint. Quotas are independent daily pools per model
family, so the quota view shows a pool only after Google reported its daily cap,
with the reset time when known.

## Settings

`google-ai-ultra`: `auth_path` (absolute), `client_id`, `client_secret`,
`base_url`, `model`, `api_auth` (`bearer` default, or `dpop`). `gemini`: `api_key` (else `GEMINI_API_KEY`),
`base_url`, `model`, `api` (`interactions` default, or `generate_content`). Unknown keys are rejected.

Both types also take `extra_headers`: header names mapped to value templates, sent
on every generation request (not on catalog or token calls). A template is literal
text plus `{conversation_id}`, the opaque per-agent, per-session routing id; `{{`
and `}}` are literal braces. A header using `{conversation_id}` is left out of a
request that has none. Unknown variables, invalid names or values, and names the
provider owns (`x-goog-api-key`, `dpop`, `user-agent`, `authorization`,
`content-type`, `accept`, ...) fail startup.

A `google-ai-ultra` `base_url` must be on `https://generativelanguage.googleapis.com`
(any API version path): its requests carry the user's Google sign-in, which is
never sent to another origin. Gateways and other endpoints take the `gemini`
type with an API key.

## Status before Google enables the client

Signing in grants the plan scope to bruh's client, but plan requests work only
once Google has enabled that client for the plan. Until a plan request from the
built-in client has succeeded once, the model picker labels the plan models
"signed in; plan requests not yet enabled by Google", and `bruh providers
google-ai-ultra/<name> login` says so. The first successful plan response is
recorded beside the credential (`google-ai-ultra.confirmed`) and the label goes
away. An instance with its own `client_id` is not labeled.

Provider setup lists `google-ai-ultra` last under the coding subscriptions, with a
summary that says it is not usable yet; that text goes when Google enables the
client. A signed-in instance is listed as working on this machine all the same. `gemini` is listed under API keys.

## Tests

All tests run offline against local servers: DPoP proof shape and signature
verification, code-derived `jti`, nonce challenge and reuse, clock-skew retry,
dead-grant and client-disabled classification, the browser sign-in through the
loopback callback, plan-off and re-consent, revocation, stream folding and
replay, and error classification.
