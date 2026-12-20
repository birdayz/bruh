#!/bin/sh
# Installs bruh from a GitHub release.
#
#   curl -fsSL https://github.com/birdayz/bruh/releases/latest/download/bruh-installer.sh | sh
#   curl -fsSL .../bruh-installer.sh | sh -s -- --version v0.1.0
#
# bruh is one binary (Linux: static musl, no libc needed; macOS: universal).
# Every download is verified against the release's SHA256SUMS; if cosign is
# installed the signature of SHA256SUMS is verified too (see --help).

set -eu

REPO="birdayz/bruh"
# Identity of the release workflow that signs SHA256SUMS (keyless, Sigstore).
SIGNER_IDENTITY_REGEXP="^https://github.com/$REPO/.github/workflows/release.yml@refs/tags/v"
SIGNER_ISSUER="https://token.actions.githubusercontent.com"

usage() {
  cat <<'EOF'
Install bruh from a GitHub release.

Usage: bruh-installer.sh [options]

Options:
  -v, --version TAG        Release to install, e.g. v0.1.0 (default: the latest release)
  -d, --install-dir DIR    Where to put bruh (default: ~/.local/bin, or /usr/local/bin as root)
      --no-skills          Do not install the bundled skills into ~/.bruh/skills
      --require-signature  Fail unless the SHA256SUMS signature was verified (needs cosign)
      --uninstall          Remove what this script installed (config and sessions in ~/.bruh are kept)
  -h, --help               This help

Environment (the options win): BRUH_VERSION, BRUH_INSTALL_DIR,
BRUH_BASE_URL (where the release files are; for mirrors and tests).

Uninstall by hand: rm <dir>/bruh, and the bundled skills ~/.bruh/skills/bruh-*.
Your configuration and sessions live in ~/.bruh and are not removed.
EOF
}

say() { printf '%s\n' "$*" >&2; }
die() { say "bruh installer: $*"; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

version="${BRUH_VERSION:-}"
dir="${BRUH_INSTALL_DIR:-}"
skills=1
require_sig=0
uninstall=0

while [ $# -gt 0 ]; do
  case "$1" in
    -v | --version) [ $# -ge 2 ] || die "$1 needs a value"; version="$2"; shift ;;
    --version=*) version="${1#*=}" ;;
    -d | --install-dir) [ $# -ge 2 ] || die "$1 needs a value"; dir="$2"; shift ;;
    --install-dir=*) dir="${1#*=}" ;;
    --no-skills) skills=0 ;;
    --require-signature) require_sig=1 ;;
    --uninstall) uninstall=1 ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; die "unknown option '$1'" ;;
  esac
  shift
done

if [ -z "$dir" ]; then
  if [ "$(id -u)" = 0 ]; then dir=/usr/local/bin; else dir="${HOME:?HOME is not set}/.local/bin"; fi
fi
skills_dir="${HOME:-/root}/.bruh/skills"

if [ "$uninstall" = 1 ]; then
  if [ -e "$dir/bruh" ] || [ -L "$dir/bruh" ]; then rm -f "$dir/bruh" && say "removed $dir/bruh"; fi
  # Only the skills bruh ships (bruh-*); skills you added stay.
  for s in "$skills_dir"/bruh-*; do
    if [ -d "$s" ]; then rm -rf "$s" && say "removed $s"; fi
  done
  say "Your configuration and sessions in ~/.bruh were left alone."
  exit 0
fi

fetch() { # URL DEST
  case "$1" in
    file://*) cp "${1#file://}" "$2" 2>/dev/null || die "cannot read $1" ;;
    *)
      if have curl; then
        curl -fsSL --retry 3 -o "$2" "$1" || die "cannot download $1"
      elif have wget; then
        wget -q -O "$2" "$1" || die "cannot download $1"
      else
        die "need curl or wget"
      fi
      ;;
  esac
}

sha256_of() {
  if have sha256sum; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif have shasum; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    die "need sha256sum or shasum to verify downloads"
  fi
}

latest_tag() {
  url=""
  if have curl; then
    url=$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest") || url=""
  elif have wget; then
    url=$(wget -S --spider --max-redirect=0 "https://github.com/$REPO/releases/latest" 2>&1 | sed -n 's/^ *[Ll]ocation: *//p' | tr -d '\r' | head -n 1) || url=""
  fi
  [ -n "$url" ] || die "cannot find the latest release; use --version"
  printf '%s' "${url##*/}"
}

case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=darwin ;;
  *) die "unsupported OS $(uname -s) (bruh runs on Linux and macOS)" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=amd64 ;;
  aarch64 | arm64) arch=arm64 ;;
  *) die "unsupported CPU $(uname -m)" ;;
esac
# One universal binary covers both Mac architectures.
if [ "$os" = darwin ]; then arch=universal; fi

[ -n "$version" ] || version=$(latest_tag)
tag="$version"
case "$tag" in v[0-9]*) ;; [0-9]*) tag="v$tag" ;; *) die "bad release tag '$tag' (expected e.g. v0.1.0)" ;; esac

base="${BRUH_BASE_URL:-https://github.com/$REPO/releases/download/$tag}"
tmp=$(mktemp -d) || die "cannot create a temporary directory"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "bruh $tag for $os/$arch"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS"

# Signature of SHA256SUMS (keyless Sigstore bundle written by the release workflow).
sig=skipped
if have cosign; then
  if (fetch "$base/SHA256SUMS.sigstore.json" "$tmp/SHA256SUMS.sigstore.json") 2>/dev/null; then
    if cosign verify-blob --bundle "$tmp/SHA256SUMS.sigstore.json" \
      --certificate-identity-regexp "$SIGNER_IDENTITY_REGEXP" --certificate-oidc-issuer "$SIGNER_ISSUER" \
      "$tmp/SHA256SUMS" >/dev/null 2>&1; then
      sig=verified
    else
      die "the signature of SHA256SUMS does not verify (is this really a release of $REPO?)"
    fi
  fi
fi
if [ "$sig" = skipped ] && [ "$require_sig" = 1 ]; then
  die "--require-signature: cosign is missing or the release has no SHA256SUMS.sigstore.json"
fi
say "signature: $sig"

# Downloads NAME from the release into $tmp and checks it against SHA256SUMS.
get() {
  fetch "$base/$1" "$tmp/$1"
  want=$(awk -v n="$1" 'substr($0, 1, 64) ~ /^[0-9a-fA-F]+$/ && length($0) == 66 + length(n) && substr($0, 65, 1) == " " && (substr($0, 66, 1) == " " || substr($0, 66, 1) == "*") && substr($0, 67) == n { print tolower(substr($0, 1, 64)); exit }' "$tmp/SHA256SUMS")
  [ -n "$want" ] || die "SHA256SUMS has no entry for $1"
  got=$(sha256_of "$tmp/$1")
  [ "$want" = "$got" ] || die "checksum mismatch for $1 (expected $want, got $got)"
}

name="bruh_${tag}_${os}_${arch}.tar.gz"
say "Downloading $name"
get "$name"
mkdir -p "$tmp/x"
tar -xzf "$tmp/$name" -C "$tmp/x" || die "cannot unpack $name"
[ -f "$tmp/x/bruh" ] || die "$name has no bruh binary"
mkdir -p "$dir" || die "cannot create $dir"
install -m 755 "$tmp/x/bruh" "$dir/bruh" 2>/dev/null || { cp "$tmp/x/bruh" "$dir/bruh" && chmod 755 "$dir/bruh"; } \
  || die "cannot write $dir/bruh; use --install-dir"
# A browser download on macOS is quarantined; a curl download is not, but a copy may carry it.
if [ "$os" = darwin ] && have xattr; then xattr -d com.apple.quarantine "$dir/bruh" 2>/dev/null || true; fi
say "Installed $("$dir/bruh" --version) to $dir/bruh"

if [ "$skills" = 1 ] && [ -d "$tmp/x/skills" ]; then
  mkdir -p "$skills_dir" || die "cannot create $skills_dir"
  for src in "$tmp/x/skills"/*/; do
    s=$(basename "$src")
    # Replaced whole, so a removed file does not linger.
    rm -rf "$skills_dir/$s.new"
    if ! { cp -R "$src" "$skills_dir/$s.new" && rm -rf "${skills_dir:?}/$s" && mv "$skills_dir/$s.new" "$skills_dir/$s"; }; then
      die "cannot install the skill $s into $skills_dir"
    fi
  done
  say "Installed the bundled skills into $skills_dir"
fi

case ":$PATH:" in
  *":$dir:"*) ;;
  *) say "Note: $dir is not in your PATH. Add it, e.g.: export PATH=\"$dir:\$PATH\"" ;;
esac
say "Next: bruh             (interactive terminal UI)"
say "      bruh --help      (one-shot prompts, the web UI, the daemon)"
say "Uninstall: bruh-installer.sh --uninstall   (see --help)"
