#!/usr/bin/env bash
# Build the release workspace and assemble a relocatable mini-harness bundle.
#
# Usage:
#   scripts/package.sh
#
# Output:
#   dist/mini-harness-<version>-<os>-<arch>/        bundle directory
#   dist/mini-harness-<version>-<os>-<arch>.tar.gz  archive of the bundle
#
# The bundle contains the two binaries, the official plugins/ directory,
# README.md, PLUGINS.md (and LICENSE when present). The script is safe to
# re-run: it rebuilds the release binaries, removes dist/ and recreates it,
# and smoke-tests the packaged binary before archiving.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Cargo is often installed under ~/.cargo/bin but absent from a non-login
# shell's PATH; pick it up when present.
if ! command -v cargo >/dev/null 2>&1 && [ -x "${HOME:-}/.cargo/bin/cargo" ]; then
  export PATH="${HOME}/.cargo/bin:${PATH}"
fi

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: cargo not found; install Rust (https://rustup.rs) or add cargo to PATH" >&2
  exit 1
fi

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' crates/mini-harness/Cargo.toml | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "error: cannot read mini-harness version from crates/mini-harness/Cargo.toml" >&2
  exit 1
fi

OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
NAME="mini-harness-${VERSION}-${OS}-${ARCH}"
DIST="$ROOT/dist"
BUNDLE="$DIST/$NAME"
ARCHIVE="$DIST/$NAME.tar.gz"

echo "==> building release workspace (version $VERSION)"
cargo build --release --workspace

for bin in mini-harness mini-harness-ext; do
  if [ ! -x "target/release/$bin" ]; then
    echo "error: missing release binary target/release/$bin" >&2
    exit 1
  fi
done

echo "==> staging $BUNDLE"
rm -rf "$DIST"
mkdir -p "$BUNDLE"
install -m 0755 target/release/mini-harness "$BUNDLE/mini-harness"
install -m 0755 target/release/mini-harness-ext "$BUNDLE/mini-harness-ext"
cp -R plugins "$BUNDLE/plugins"
for doc in README.md PLUGINS.md LICENSE; do
  if [ -f "$doc" ]; then
    cp "$doc" "$BUNDLE/$doc"
  fi
done

echo "==> smoke-testing the bundle"
SMOKE_DATA="$(mktemp -d "${TMPDIR:-/tmp}/mini-harness-package.XXXXXX")"
cleanup() { rm -rf "$SMOKE_DATA"; }
trap cleanup EXIT

# Run from an unrelated directory so the default plugin dir is proven to be
# <exe_dir>/plugins and not tied to the current working directory.
(
  cd "$SMOKE_DATA"
  "$BUNDLE/mini-harness" --version
  plugins_out="$("$BUNDLE/mini-harness" --data-dir "$SMOKE_DATA" --command plugins)"
  echo "$plugins_out" | grep -q "plugins: 7/13 enabled, 7 running" || {
    echo "error: packaged plugins did not load as expected:" >&2
    echo "$plugins_out" >&2
    exit 1
  }
  "$BUNDLE/mini-harness" --data-dir "$SMOKE_DATA" --command help >/dev/null
  "$BUNDLE/mini-harness" --data-dir "$SMOKE_DATA" --command help | grep -q "/compact" || {
    echo "error: /compact plugin command missing from help" >&2
    exit 1
  }
)
if [ -e "$BUNDLE/data" ]; then
  echo "error: smoke test wrote data/ into the bundle" >&2
  exit 1
fi

echo "==> archiving $ARCHIVE"
tar -C "$DIST" -czf "$ARCHIVE" "$NAME"

echo "==> done"
echo "bundle:  $BUNDLE"
echo "archive: $ARCHIVE ($(du -h "$ARCHIVE" | cut -f1))"
