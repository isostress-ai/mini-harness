#!/usr/bin/env bash
# Build the release workspace and assemble a relocatable mini-harness bundle.
#
# Usage:
#   scripts/package.sh
#   scripts/package.sh --print-version   print the resolved version and exit
#
# Output:
#   dist/mini-harness-<version>-<os>-<arch>/        bundle directory
#   dist/mini-harness-<version>-<os>-<arch>.tar.gz  archive of the bundle
#   dist/mini-harness-<version>-<os>-<arch>.sha256  SHA256 manifest of the
#                                                   bundle files and archive
#
# Release hygiene:
#   * The build remaps builder paths out of the binaries: $HOME -> /build and
#     $HOME/.cargo -> /cargo (the later flag wins for paths under $HOME/.cargo).
#     The remap flags are appended to any RUSTFLAGS already present in the
#     environment instead of replacing them.
#   * `/rustc/<commit-hash>` strings are expected and accepted: they come from
#     the precompiled standard library shipped with the Rust toolchain and
#     contain only the rustc commit hash, never a user or build-host path.
#     Stable rustc cannot remap them without `-Z build-std`.
#   * The `.comment` section (rustc version banner) is removed from the
#     packaged binaries with objcopy when available.
#   * The archive is normalized: members have no leading `./`, are owned by
#     uid/gid 0, carry mtime 0, and are sorted by name (GNU tar), so it does
#     not depend on the builder's account, time zone or clock.
#   * The bundle is staged under dist/.staging and moved to its final path only
#     after the binary string self-checks and the smoke tests pass. The smoke
#     tests use a temporary --data-dir outside the bundle, so no data/ or
#     config.json is written into the packaged tree.
#   * The script verifies that the bundled docs and plugins match the source
#     tree, that extracting the archive reproduces the bundle byte-for-byte,
#     and that the SHA256 manifest verifies.
#
# The script is safe to re-run: it rebuilds the release binaries, removes the
# previous dist/ contents, and recreates the bundle, archive and manifest.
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

# The version lives in the root manifest's [workspace.package] section and is
# inherited by every crate; ask Cargo for the resolved version of the
# mini-harness package and fall back to parsing the root manifest directly.
VERSION="$(cargo pkgid -p mini-harness 2>/dev/null | sed -n 's/.*#//p' || true)"
if [ -z "$VERSION" ]; then
  VERSION="$(awk '/^\[workspace\.package\]/{ f=1; next } /^\[/{ f=0 } f && /^version = "/{ gsub(/^version = "|"$/, "", $0); print; exit }' Cargo.toml)"
fi
if [ -z "$VERSION" ]; then
  echo "error: cannot read mini-harness version from the workspace (Cargo.toml [workspace.package])" >&2
  exit 1
fi

if [ "${1:-}" = "--print-version" ]; then
  printf '%s\n' "$VERSION"
  exit 0
fi

OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
ARCH="$(uname -m)"
NAME="mini-harness-${VERSION}-${OS}-${ARCH}"
DIST="$ROOT/dist"
BUNDLE="$DIST/$NAME"
ARCHIVE="$DIST/$NAME.tar.gz"
MANIFEST="$DIST/$NAME.sha256"
STAGING_ROOT="$DIST/.staging"
STAGE="$STAGING_ROOT/$NAME"

# Keep any caller-provided RUSTFLAGS and append the release remaps. Apply the
# generic $HOME remap first and the more specific cargo-home remap second;
# rustc uses the last matching prefix, so cargo registry paths become /cargo/...
HOME_PREFIX="${HOME%/}"
REMAPPED_FLAGS="--remap-path-prefix=${HOME_PREFIX}=/build --remap-path-prefix=${HOME_PREFIX}/.cargo=/cargo"
export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }${REMAPPED_FLAGS}"

if [ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
  echo "warning: CARGO_ENCODED_RUSTFLAGS is set and takes precedence over RUSTFLAGS; the binary path self-check below fails if remapping is lost" >&2
fi

echo "==> building release workspace (version $VERSION, locked)"
rm -rf "$DIST"
cargo build --release --workspace --locked

for bin in mini-harness mini-harness-ext; do
  if [ ! -x "target/release/$bin" ]; then
    echo "error: missing release binary target/release/$bin" >&2
    exit 1
  fi
done

# Temp staging: build the bundle away from its final path so a failed check
# never leaves a half-written release directory behind. The trap removes the
# staging tree and the temporary smoke/verification directories on any exit.
STAGE_DIR=""
SMOKE_DATA=""
VERIFY_DIR=""
cleanup() {
  if [ -n "$STAGE_DIR" ]; then rm -rf "$STAGE_DIR"; fi
  if [ -n "$SMOKE_DATA" ]; then rm -rf "$SMOKE_DATA"; fi
  if [ -n "$VERIFY_DIR" ]; then rm -rf "$VERIFY_DIR"; fi
  return 0
}
trap cleanup EXIT

echo "==> staging $NAME"
STAGE_DIR="$STAGING_ROOT"
mkdir -p "$STAGE"
install -m 0755 target/release/mini-harness "$STAGE/mini-harness"
install -m 0755 target/release/mini-harness-ext "$STAGE/mini-harness-ext"
cp -R plugins "$STAGE/plugins"
for doc in README.md PLUGINS.md LICENSE; do
  if [ -f "$doc" ]; then
    cp "$doc" "$STAGE/$doc"
  fi
done

# Drop the rustc version banner when a binutils tool is available. The
# workspace release profile already strips symbols; `.comment` survives strip.
if command -v objcopy >/dev/null 2>&1; then
  for bin in mini-harness mini-harness-ext; do
    objcopy --remove-section .comment "$STAGE/$bin"
  done
elif command -v strip >/dev/null 2>&1; then
  for bin in mini-harness mini-harness-ext; do
    strip --remove-section=.comment "$STAGE/$bin"
  done
else
  echo "warning: neither objcopy nor strip found; rustc .comment section retained" >&2
fi

if ! command -v strings >/dev/null 2>&1; then
  echo "error: strings (binutils) is required for the binary path self-check" >&2
  exit 1
fi

# Builder paths and user identity must not survive into the release binaries.
# `strings` counts are intentionally simple so the same check can be re-run by
# hand. `/rustc/` is counted and printed for the record but not rejected: see
# the release hygiene note above.
USER_NAME="$(id -un 2>/dev/null || whoami 2>/dev/null || true)"
echo "==> checking packaged binaries for builder paths"
for bin in mini-harness mini-harness-ext; do
  file="$STAGE/$bin"
  home_hits="$(strings -a "$file" | grep -cF -- '/home/' || true)"
  users_hits="$(strings -a "$file" | grep -cF -- '/Users/' || true)"
  home_env_hits=0
  if [ -n "${HOME:-}" ] && [ "${HOME}" != "/" ]; then
    home_env_hits="$(strings -a "$file" | grep -cF -- "${HOME}" || true)"
  fi
  user_hits=0
  if [ -n "$USER_NAME" ]; then
    user_hits="$(strings -a "$file" | grep -ciF -- "$USER_NAME" || true)"
  fi
  rustc_hits="$(strings -a "$file" | grep -cF -- '/rustc/' || true)"
  if [ "$home_hits" -ne 0 ] || [ "$home_env_hits" -ne 0 ] || [ "$users_hits" -ne 0 ] || [ "$user_hits" -ne 0 ]; then
    echo "error: $bin still embeds builder paths or user identity" >&2
    echo "       /home/=$home_hits /Users/=$users_hits HOME=$home_env_hits user($USER_NAME)=$user_hits" >&2
    patterns=('/home/' '/Users/')
    if [ -n "${HOME:-}" ] && [ "${HOME}" != "/" ]; then patterns+=("$HOME"); fi
    if [ -n "$USER_NAME" ]; then patterns+=("$USER_NAME"); fi
    samples="$(strings -a "$file" | grep -iF -e "${patterns[@]}" | head -n 10 || true)"
    if [ -n "$samples" ]; then printf '%s\n' "$samples" >&2; fi
    exit 1
  fi
  echo "    $bin: /home/=0, /Users/=0, HOME=0, user($USER_NAME)=0, /rustc/=$rustc_hits"
done
echo "    (/rustc/<commit-hash> entries are accepted: precompiled standard library paths, no personal data)"

echo "==> verifying bundled files match the source tree"
for doc in README.md PLUGINS.md LICENSE; do
  if [ -f "$doc" ] && ! cmp -s "$doc" "$STAGE/$doc"; then
    echo "error: packaged $doc differs from the source tree copy" >&2
    exit 1
  fi
done
if ! diff -r plugins "$STAGE/plugins" >/dev/null 2>&1; then
  echo "error: packaged plugins/ differs from the source plugins/ tree" >&2
  exit 1
fi

echo "==> smoke-testing the staged bundle"
SMOKE_DATA="$(mktemp -d "${TMPDIR:-/tmp}/mini-harness-package.XXXXXX")"

# Run from an unrelated directory so the default plugin dir is proven to be
# <exe_dir>/plugins and not tied to the current working directory.
(
  cd "$SMOKE_DATA"
  "$STAGE/mini-harness" --version
  plugins_out="$("$STAGE/mini-harness" --data-dir "$SMOKE_DATA" --command plugins)"
  grep -q "plugins: 7/13 enabled, 7 running" <<<"$plugins_out" || {
    echo "error: packaged plugins did not load as expected:" >&2
    echo "$plugins_out" >&2
    exit 1
  }
  help_out="$("$STAGE/mini-harness" --data-dir "$SMOKE_DATA" --command help)"
  grep -q "/compact" <<<"$help_out" || {
    echo "error: /compact plugin command missing from help" >&2
    exit 1
  }
)
if [ -e "$STAGE/data" ] || [ -e "$STAGE/config.json" ]; then
  echo "error: smoke test wrote data/ or config.json into the bundle" >&2
  exit 1
fi

echo "==> finalizing $BUNDLE"
mv "$STAGE" "$BUNDLE"

echo "==> archiving $ARCHIVE"
# GNU tar normalizes ownership, mtime and member order. The member name has no
# leading "./" so extraction creates only <name>/... entries.
TZ=UTC LC_ALL=C tar \
  --owner=0 --group=0 --numeric-owner --mtime='@0' --sort=name \
  -C "$DIST" -cf - "$NAME" | gzip -n > "$ARCHIVE"

echo "==> verifying archive"
VERIFY_DIR="$(mktemp -d "${TMPDIR:-/tmp}/mini-harness-package-verify.XXXXXX")"

# Capture the listing instead of piping into `grep -q`: with `pipefail`, an
# early grep match closes the pipe and makes `tar` fail with SIGPIPE, which
# would turn a detected violation into an apparent success.
members="$(tar -tzf "$ARCHIVE")"
if grep -qE '(^|/)\./' <<<"$members"; then
  echo "error: archive contains entries with a ./ prefix" >&2
  exit 1
fi
if grep -qE '(^|/)(\.git|docs|target|audit|data)(/|$)' <<<"$members"; then
  echo "error: archive contains development or runtime leftovers" >&2
  exit 1
fi
bad_owners="$(tar --numeric-owner -tvzf "$ARCHIVE" | awk '$2 != "0/0" { print $2 }' | sort -u)"
if [ -n "$bad_owners" ]; then
  echo "error: archive entries are not owned by 0/0: $bad_owners" >&2
  exit 1
fi
bad_mtimes="$(TZ=UTC LC_ALL=C tar -tvzf "$ARCHIVE" | awk '{ print $4, $5 }' | grep -v '^1970-01-01 00:00$' | sort -u || true)"
if [ -n "$bad_mtimes" ]; then
  echo "error: archive entries have unexpected mtimes: $bad_mtimes" >&2
  exit 1
fi

tar -xzf "$ARCHIVE" -C "$VERIFY_DIR"
if ! diff -r "$BUNDLE" "$VERIFY_DIR/$NAME" >/dev/null 2>&1; then
  echo "error: extracted archive does not match the staged bundle" >&2
  exit 1
fi

echo "==> writing SHA256 manifest"
(
  cd "$DIST"
  find "$NAME" -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum
  sha256sum "$NAME.tar.gz"
) > "$MANIFEST"
if ! ( cd "$DIST" && sha256sum -c "$NAME.sha256" >/dev/null ); then
  echo "error: SHA256 manifest failed to verify" >&2
  exit 1
fi

echo "==> done"
echo "bundle:   $BUNDLE ($(du -sh "$BUNDLE" | cut -f1))"
echo "archive:  $ARCHIVE ($(du -h "$ARCHIVE" | cut -f1))"
echo "manifest: $MANIFEST"
echo "sha256:   $(sha256sum "$ARCHIVE" | cut -d' ' -f1)  $(basename "$ARCHIVE")"
