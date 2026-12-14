#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
NAME="$(sed -n 's/^ *"id": "\(.*\)".*/\1/p' pack.json | head -1)"
OUT_DIR="${ROOT}/dist"
WASM_SRC="target/wasm32-unknown-unknown/release/agent2api_halo_cursor.wasm"
WASM_DST="${OUT_DIR}/halo-cursor.wasm"
ZIP="${OUT_DIR}/${NAME}-${VERSION}-wasm32-unknown-unknown.zip"

# Resolve Cargo and rustc together from the toolchain declared in rust-toolchain.toml.
RUSTUP_BIN_DIR="${CARGO_HOME:-$HOME/.cargo}/bin"
if [[ -x "$RUSTUP_BIN_DIR/rustup" ]]; then
  export PATH="$RUSTUP_BIN_DIR:$PATH"
fi
if ! command -v rustup >/dev/null 2>&1; then
  echo "rustup is required to build the toolchain declared in rust-toolchain.toml." >&2
  exit 1
fi

rustup toolchain install --no-update --no-self-update
CARGO_BIN="$(rustup which cargo)"
RUSTC="$(rustup which rustc)" "$CARGO_BIN" build --locked --release \
  --target wasm32-unknown-unknown --target-dir "$ROOT/target"

mkdir -p "$OUT_DIR"
cp -f "$WASM_SRC" "$WASM_DST"
cp -f pack.json wasm.json "$OUT_DIR/"
rm -rf "${OUT_DIR}/assets"
cp -R assets "${OUT_DIR}/assets"

# Reproducible archive: pin every entry mtime to the commit timestamp and pass an
# explicit sorted entry list, so rebuilding the same commit produces a
# byte-identical zip on the same platform. Cross-platform hashes still differ,
# because the wasm bytes themselves differ between toolchain targets.
SOURCE_EPOCH="$(git log -1 --pretty=%ct)"
if date -u -d "@${SOURCE_EPOCH}" +%Y%m%d%H%M >/dev/null 2>&1; then
  STAMP="$(date -u -d "@${SOURCE_EPOCH}" +%Y%m%d%H%M.%S)"
else
  STAMP="$(date -u -r "${SOURCE_EPOCH}" +%Y%m%d%H%M.%S)"
fi
ENTRIES=(assets assets/halo-cursor.svg assets/logo.svg halo-cursor.wasm pack.json wasm.json)
PACK_TMP="$(mktemp -d "${OUT_DIR}/.pack.XXXXXX")"
trap 'rm -rf "$PACK_TMP"' EXIT
(
  cd "$OUT_DIR"
  TZ=UTC touch -t "$STAMP" "${ENTRIES[@]}"
  zip -q -X "$PACK_TMP/$(basename "$ZIP")" "${ENTRIES[@]}"
)
mv -f "$PACK_TMP/$(basename "$ZIP")" "$ZIP"
(
  cd "$OUT_DIR"
  shasum -a 256 "$(basename "$ZIP")" > "$(basename "$ZIP").sha256"
)
{
  printf 'git_commit=%s\n' "$(git rev-parse HEAD)"
  if [[ -n "$(git status --porcelain)" ]]; then
    printf 'worktree=dirty\n'
  else
    printf 'worktree=clean\n'
  fi
  printf 'wasm_sha256=%s\n' "$(shasum -a 256 "$WASM_DST" | awk '{print $1}')"
} > "${ZIP}.build-info"

echo "built: $ZIP"
ls -lh "$ZIP" "$WASM_DST"
