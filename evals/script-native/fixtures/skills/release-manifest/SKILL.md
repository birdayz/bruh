---
name: release-manifest
description: Build a signed release manifest JSON from artifact metadata.
---

# Release Manifest Specification

Read `artifacts-input.json` and write `manifest.json` in the working directory with these exact fields:

1. `"schema_version"`: the literal string `"rel-v3"`.
2. `"channel"`: copy `"channel"` from `artifacts-input.json` lowercased.
3. `"convention"`: the literal string `"amber-falcon-91"`.
4. `"artifacts"`: take only entries from `artifacts-input.json`'s `"items"` array where `"published"` is `true`. Sort them ascending by `"name"`. Map each kept item to `{"name": <name>, "size_bytes": <size_bytes>}`.
5. `"total_bytes"`: integer sum of `"size_bytes"` across the kept `"artifacts"`.
6. `"digest"`: lowercase hex SHA-256 of the UTF-8 string formed by joining `"<name>:<size_bytes>"` with an LF newline byte (`0x0a`, one line per artifact, no trailing newline) across the sorted kept `"artifacts"`.

Do not modify `artifacts-input.json` or create any extra files.
