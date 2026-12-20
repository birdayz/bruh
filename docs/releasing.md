# Releasing bruh

A tag push builds the artifacts and **drafts** a GitHub release. Publishing the draft
updates the AUR. CI (`.github/workflows/ci.yml`) builds, lints and tests every pull
request on Linux and macOS.

## Artifacts

| What | Platform | File |
|---|---|---|
| `bruh` | Linux x86_64 (static, musl) | `bruh_vX.Y.Z_linux_amd64.tar.gz` |
| `bruh` | Linux aarch64 (static, musl) | `bruh_vX.Y.Z_linux_arm64.tar.gz` |
| `bruh` | macOS, universal (x86_64 + arm64, macOS 12 or newer) | `bruh_vX.Y.Z_darwin_universal.tar.gz` |
| checksums | | `SHA256SUMS` and its Sigstore bundle `SHA256SUMS.sigstore.json` |
| installer | | `bruh-installer.sh` |
| AUR package | rendered for this release | `bruh-bin.PKGBUILD` |

Every archive is flat: `bruh`, `LICENSE`, `README.md` and `skills/` (the bundled
skills). `scripts/release/package.sh` makes it; `packaging/install.sh` and the AUR
templates expect exactly that layout. Change them together.

- **Linux** binaries are built by `scripts/release/build-linux.sh` in a pinned Alpine Rust
  image, linked against Alpine's musl with OpenSSL and the unwinder static, so they run on
  any Linux of their architecture. The same image builds the benchmark binary
  (`bench/build.sh`) and pins CI's toolchain.
- **macOS**: both architectures are built on a macOS runner and joined with `lipo`. The
  binary is not signed or notarized yet. The installer removes the quarantine flag; a
  binary unpacked by hand from a browser download needs
  `xattr -d com.apple.quarantine bruh`.

`bruh --version` names the version and, for a release build, the commit.

There is deliberately **no dependency cache** in `release.yml`: a poisoned cache must
not reach a release binary.

## Verifying a download

On a tag push, Sigstore signs `SHA256SUMS` with the workflow's OIDC identity, and every
archive gets a GitHub build-provenance attestation:

```sh
sha256sum --check --ignore-missing SHA256SUMS
cosign verify-blob --bundle SHA256SUMS.sigstore.json \
  --certificate-identity-regexp '^https://github.com/birdayz/bruh/.github/workflows/release.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS
gh attestation verify bruh_vX.Y.Z_linux_amd64.tar.gz --repo birdayz/bruh
```

`bruh-installer.sh` always checks the checksums, and the signature too when `cosign` is
installed (`--require-signature` makes that mandatory).

For scripts and CI, use `pipefail` so a failed download fails the pipeline:

```bash
set -eo pipefail
curl -fsSL https://github.com/birdayz/bruh/releases/latest/download/bruh-installer.sh | sh
```

## Cutting a release

1. On a release branch from `main`, set `workspace.package.version` in `Cargo.toml` to
   `X.Y.Z`, refresh `Cargo.lock` (`cargo check`), and move the `[Unreleased]` notes in
   `CHANGELOG.md` under `## [X.Y.Z] - DATE`.
2. Open a pull request and wait for review and CI. Tag the reviewed head:
   `git tag vX.Y.Z <commit> && git push origin vX.Y.Z`.
3. `release.yml`: `plan` checks that tag, version and changelog agree; `build` makes the
   three binaries, smoke-tests them and installs each archive with the installer; `release`
   writes `SHA256SUMS` and the PKGBUILD, signs and attests, and drafts the release with the
   changelog section, install and verification instructions as notes. A version with a
   `-` (`0.2.0-rc.1`) is marked pre-release.
4. Check the draft: download an archive for your platform, run `bruh --version`, and try
   the installer against the draft (`BRUH_BASE_URL` pointing at a local copy of the
   assets works too). Then publish the draft.
5. `publish.yml` runs on publish and pushes `bruh-bin` and `bruh-git` to the AUR (the
   deploy action generates `.SRCINFO` from the pushed PKGBUILD). Pre-releases skip it.
   `workflow_dispatch` with a tag re-runs it.
6. Merge the release pull request with a merge commit, so the tag stays in `main`'s history.

A dry run without tagging: run Release from the Actions tab (`workflow_dispatch`). It
builds and renders everything and uploads it as a workflow artifact, but signs and
publishes nothing.

## AUR: one-time setup

`publish.yml` needs the repository secret `AUR_KEY`: the private SSH key of the AUR
account that maintains `bruh-bin` and `bruh-git`.

1. Make a key just for this bot: `ssh-keygen -t ed25519 -C "bruh release bot" -f aur_bruh -N ""`.
2. Add `aur_bruh.pub` on the AUR under *My Account → SSH Public Key*. The field takes one
   key per line, so it can sit next to keys of other projects.
3. Add the private key (`aur_bruh`, the whole file) as the repository secret `AUR_KEY`,
   then delete the local copy.
4. The first push creates both packages under that account.

Manual fallback, on a machine with `makepkg` and the key: download `bruh-bin.PKGBUILD`
from the release, then in a clone of `ssh://aur@aur.archlinux.org/bruh-bin.git` replace
`PKGBUILD`, run `makepkg --printsrcinfo > .SRCINFO`, commit and push.
