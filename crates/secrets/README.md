# `bruh-secrets`

Vault-backed secret broker, tool-boundary approval/substitution middleware,
output leak guard, and native Bitwarden server API client (`crates/secrets`).

Architecture and core invariants live in [`docs/specs/secrets.md`](../../docs/specs/secrets.md).
This README documents the Bitwarden-specific server protocol, cryptography,
headers, and local storage contract.

---

## Bitwarden protocol (`src/bitwarden/`)

`BitwardenVault` implements `VaultProvider` directly against the Bitwarden
server REST/OAuth endpoints of self-hosted Bitwarden and Vaultwarden servers,
without spawning `bw`, `rbw`, or `bw serve`.

**Hosted Bitwarden Cloud is not supported.** The password login below has to
name an OAuth client id the server registers, and the ids the server software
registers belong to Bitwarden's own applications. Presenting them to Bitwarden's
hosted service would identify bruh as Bitwarden's official CLI, so a `server`
on `bitwarden.com` or `bitwarden.eu` (any host, including `vault.`,
`identity.` and `api.`) is refused at configuration and unlock time. Use a
self-hosted server whose operator allows this client.

### Endpoint URL mapping (`api.rs`)

Configured `server` URLs must use `https://` (plain `http://` is permitted only
for loopback hosts `localhost`, `127.0.0.1`, `::1`, used in local tests).
Redirects are disabled and credentials/query/fragment parts in `server` are
rejected.

- `bitwarden.com` / `bitwarden.eu` hosts -> refused (see above)
- Any other server `<base>` (self-hosted / Vaultwarden / loopback test server) ->
  - Identity: `<base>/identity`
  - API: `<base>/api`

### Required headers

All requests send:
- `Bitwarden-Client-Name: cli`
- `Bitwarden-Client-Version: 2025.1.0`
- `Device-Type: 23` (LinuxCLI), `22` (MacOsCLI), or `21` (WindowsCLI)

Self-hosted Bitwarden and Vaultwarden issue tokens only to the client ids the
server software registers; `cli` is the registered client whose password grant
fits a headless program. The name header is kept consistent
with it, and the version names the CLI release whose protocol this module
speaks, since servers decide supported features from it. The device is registered as `bruh` (`deviceName`), so the
account's device list shows bruh rather than the official CLI.

Password-grant requests to `{identity}/connect/token` additionally send:
- `Auth-Email`: URL-safe unpadded base64 (`URL_SAFE_NO_PAD`) of the trimmed,
  lowercased email address.

### Unlock & login flow (`mod.rs`, `api.rs`)

1. **Prelogin:** `POST {identity}/accounts/prelogin` with JSON `{ "email": <normalized> }`.
   Returns account KDF type and parameters (supports both camelCase and
   PascalCase JSON fields):
   - `kdf = 0` (**PBKDF2-SHA256**): `kdfIterations` (bounded `1..=10_000_000`).
     `masterKey = PBKDF2-HMAC-SHA256(password, email_norm, iterations)` (32 bytes).
   - `kdf = 1` (**Argon2id** v0x13): `kdfIterations` (`1..=100`),
     `kdfMemory` in MiB (`1..=1024`, passed as `kdfMemory * 1024` KiB),
     `kdfParallelism` (`1..=64`), salt = `SHA-256(email_norm)`.
     `masterKey = Argon2id(password, SHA256(email_norm), t, m, p, 32)` (32 bytes).
2. **Master password hash:**
   `masterPasswordHash = base64(PBKDF2-HMAC-SHA256(masterKey, password, 1))`.
   The plaintext master password is dropped/zeroized immediately after step 2.
3. **Token exchange:** `POST {identity}/connect/token`
   (`application/x-www-form-urlencoded`):
   - `grant_type=password`, `username=<email_norm>`, `password=<masterPasswordHash>`,
     `scope=api offline_access`, `client_id=cli`, `deviceType`, `deviceIdentifier`,
     `deviceName=bruh`.
   - On HTTP 200: returns `access_token`, `refresh_token`, `expires_in`, `Key`
     (encrypted user key), and optional `PrivateKey` (encrypted PKCS#8 RSA key).
4. **Second-factor & new-device verification challenges:**
   - If `{identity}/connect/token` returns HTTP 400 with non-empty
     `TwoFactorProviders` (numeric IDs `0` = Authenticator, `1` = Email,
     `2` = Duo, `3` = YubiKey, `7` = WebAuthn; email hint read from
     `TwoFactorProviders2["1"].Email`) or a new-device verification error
     (`error_description` / `ErrorModel.Message` containing `"new device"`,
     mapped to `SecondFactorProvider::EmailNewDevice`), `unlock` leaves the
     vault `Locked` with `second_factor: Some(SecondFactorChallenge)` and holds
     only `email_norm`, `masterKey`, and `masterPasswordHash` (zeroized, 5-minute
     TTL).
   - `request_second_factor_email` sends `POST {api}/two-factor/send-email-login`
     (or `POST {api}/accounts/resend-new-device-otp` for `EmailNewDevice`) with
     `{ "email": <email_norm>, "masterPasswordHash": <hash> }`.
   - `submit_second_factor` retries `POST {identity}/connect/token` with
     `twoFactorToken`, `twoFactorProvider`, `twoFactorRemember=0` (or
     `newDeviceOtp` for `EmailNewDevice`).
5. **Sync & token refresh:**
   - `GET {api}/sync?excludeDomains=true` with `Authorization: Bearer <access_token>`.
   - If `access_token` is within 30s of expiry or `/sync` returns `401 Unauthorized`,
     refreshes once via `POST {identity}/connect/token` with
     `grant_type=refresh_token`, `refresh_token=<token>`, `client_id=cli` and
     retries `/sync`.

### Key stretching & EncString cryptography (`crypto.rs`, `cipher.rs`)

- **Stretched master key (HKDF-SHA256 Expand only, no Extract):**
  `encKey = HKDF-Expand(prk = masterKey, info = "enc", len = 32)`
  `macKey = HKDF-Expand(prk = masterKey, info = "mac", len = 32)`
- **User key:** Token (or profile) `Key` is decrypted with the stretched master key
  into a 64-byte `SymmetricKey` (`enc[32] || mac[32]`).
- **Private key:** Token (or profile) `PrivateKey` is decrypted with the user key
  into PKCS#8 DER bytes (`RsaPrivateKey`).
- **Organization keys:** `Profile.Organizations[].Key` (for enabled orgs) is
  decrypted with the RSA private key (`4.<ct>` RSA-2048-OAEP-SHA1 or `3.<ct>`
  RSA-2048-OAEP-SHA256).
- **Per-item keys:** If `cipher.key` is present, it is decrypted with the user key
  (or organization key when `organizationId` is set) and used to decrypt that
  cipher's fields.
- **Supported EncString types:**
  - `2.<iv_b64>|<ct_b64>|<mac_b64>`: AES-256-CBC + PKCS#7 with Encrypt-then-MAC
    HMAC-SHA256 over raw `iv || ct`, verified in constant time (`subtle`) before
    decryption.
  - `3.<ct_b64>`: RSA-2048-OAEP-SHA256.
  - `4.<ct_b64>`: RSA-2048-OAEP-SHA1.
  - Other types (`0`, `1`, `5`, `6`, ...) are rejected with an explicit error.

### Decryption on demand & local TOTP (`cipher.rs`, `totp.rs`)

- Deleted ciphers (`deletedDate != null`) are ignored.
- `sync` decrypts folder names and item metadata (`name`, sanitized `hosts` via
  `sanitize_hosts`, `username`, custom field names/types) and retains the
  encrypted `SyncCipher` payloads in memory.
- Secret fields (`password`, `totp`, `notes`, card numbers/CVVs/expiry, identity
  SSN/passport/license, custom field values) stay encrypted and are decrypted
  solely inside `resolve_field` into `Zeroizing<String>`.
- `totp` fields compute RFC 6238 codes locally for `otpauth://totp/...` URIs
  (`SHA1`/`SHA256`/`SHA512`, custom `digits`/`period`, `encoder=steam`),
  `steam://` 5-character codes, and plain Base32 seeds.

### What is stored where

- **Memory only (zeroized on `lock`, `Drop`, or 5-minute 2FA expiry):**
  `masterKey`, `masterPasswordHash`, `access_token`, `refresh_token`,
  `user_key`, `private_key`, `org_keys`, encrypted ciphers, and decrypted
  plaintext field buffers (`Zeroizing<String>`).
- **Disk (`~/.bruh/secrets/<vault_id>.device-id`, mode `0600` under `0700` dir):**
  Only the random per-vault UUID v4 `deviceIdentifier` (path injectable via
  `BitwardenConfig::device_id_path` for tests).
- **Environment defense in depth:** `strip_vault_env` and startup environment
  sanitization continue to strip `BW_SESSION` from `bash` and `mcp` child
  environments.

---

## Tests

- `crates/secrets/tests/fixtures/gen_vectors.py`: Python oracle (`cryptography` +
  `argon2-cffi`) that generated `crates/secrets/tests/fixtures/vectors.json`.
- Unit tests in `crypto.rs` and `totp.rs` verify KDFs, HKDF stretching, EncString
  types 2/3/4, constant-time MAC failure, and RFC 6238 Appendix B TOTP vectors.
- `crates/secrets/tests/bitwarden_server.rs` runs a loopback HTTP/1.1 fake
  Bitwarden server covering PBKDF2, Argon2id, 2FA authenticator + email request,
  new-device OTP, personal + org + item-key ciphers, custom hidden fields, TOTP,
  token refresh on 401, wrong-password secret non-leakage, and `lock` zeroization.
