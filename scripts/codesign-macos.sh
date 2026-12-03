#!/usr/bin/env bash
set -euo pipefail

# Idempotent macOS code-signer for starfane binaries.
# Preserves macOS TCC permissions across rebuilds when a persistent signing
# identity (such as "Starfane Local Signer") is present in Keychain, and falls
# back to a clean io.starfane.cli ad-hoc signature otherwise.

usage() {
  cat <<'EOF'
Usage: ./scripts/codesign-macos.sh [BINARY_PATH]

Sign a macOS starfane binary (default: ~/.local/bin/starfane) with a persistent
code-signing identity so macOS TCC permissions survive rebuilds. No-op on non-macOS.

Identity resolution order:
  1. $STARFANE_CODESIGN_IDENTITY (if non-empty)
  2. "Starfane Local Signer" in `security find-identity -v -p codesigning`
  3. First valid "Developer ID Application:" or "Apple Development:" identity
  4. Ad-hoc signature (`-`) with identifier `io.starfane.cli` + setup hint
EOF
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

if [[ $# -gt 1 ]]; then
  echo "[starfane] error: unexpected arguments (see --help)" >&2
  exit 2
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
  exit 0
fi

BIN="${1:-$HOME/.local/bin/starfane}"
if [[ ! -e "$BIN" ]]; then
  echo "[starfane] error: target binary not found: $BIN" >&2
  exit 1
fi

REAL_BIN="$BIN"
if [[ -L "$BIN" ]]; then
  if command -v python3 >/dev/null 2>&1; then
    REAL_BIN="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$BIN")"
  else
    REAL_BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$(readlink "$BIN")")"
  fi
fi

if [[ ! -f "$REAL_BIN" ]]; then
  echo "[starfane] error: resolved path is not a regular file: $REAL_BIN" >&2
  exit 1
fi

list_valid_identities() {
  security find-identity -v -p codesigning 2>/dev/null | /usr/bin/awk '
    !/CSSMERR_/ && match($0, /[0-9]+\)[[:space:]]+[0-9A-Fa-f]+[[:space:]]+"[^"]+"/) {
      entry = substr($0, RSTART, RLENGTH)
      hash = entry
      sub(/^[0-9]+\)[[:space:]]+/, "", hash)
      sub(/[[:space:]]+".*$/, "", hash)
      name = entry
      sub(/^[^"]*"/, "", name)
      sub(/"$/, "", name)
      printf "%s\t%s\n", hash, name
    }
  ' || true
}

IDENTITY=""
SIGN_SPEC=""

VALID_ENTRIES="$(list_valid_identities)"

if [[ -n "${STARFANE_CODESIGN_IDENTITY:-}" ]]; then
  IDENTITY="$STARFANE_CODESIGN_IDENTITY"
  SIGN_SPEC="$STARFANE_CODESIGN_IDENTITY"
elif [[ -n "$VALID_ENTRIES" ]]; then
  local_matches="$(printf '%s\n' "$VALID_ENTRIES" | /usr/bin/awk -F'\t' '$2 == "Starfane Local Signer" { print $1 }')"
  if [[ -n "$local_matches" ]]; then
    IDENTITY="Starfane Local Signer"
    match_count="$(printf '%s\n' "$local_matches" | grep -c . || true)"
    if [[ "$match_count" -gt 1 ]]; then
      SIGN_SPEC="$(printf '%s\n' "$local_matches" | head -n 1)"
    else
      SIGN_SPEC="$IDENTITY"
    fi
  else
    apple_match="$(printf '%s\n' "$VALID_ENTRIES" | /usr/bin/awk -F'\t' '$2 ~ /^(Developer ID Application:|Apple Development:)/ { print $1 "\t" $2; exit }')"
    if [[ -n "$apple_match" ]]; then
      apple_hash="${apple_match%%$'\t'*}"
      IDENTITY="${apple_match#*$'\t'}"
      dup_count="$(printf '%s\n' "$VALID_ENTRIES" | /usr/bin/awk -F'\t' -v n="$IDENTITY" '$2 == n { c++ } END { print c+0 }')"
      if [[ "$dup_count" -gt 1 ]]; then
        SIGN_SPEC="$apple_hash"
      else
        SIGN_SPEC="$IDENTITY"
      fi
    fi
  fi
fi

# Sign on a fresh sibling inode and rename atomically so an already-running
# starfane process on Apple Silicon never hits XNU cs_invalid_page SIGKILL.
BIN_DIR="$(dirname "$REAL_BIN")"
TMP_BIN="$BIN_DIR/.$(basename "$REAL_BIN").codesign.$$"
cleanup() {
  rm -f "$TMP_BIN"
}
trap cleanup EXIT

cp -p "$REAL_BIN" "$TMP_BIN"
chmod 755 "$TMP_BIN"

if [[ -n "$IDENTITY" ]]; then
  if ! sign_err="$(codesign --force --sign "$SIGN_SPEC" --identifier "io.starfane.cli" "$TMP_BIN" 2>&1)"; then
    echo "[starfane] error: failed to sign $BIN with identity '$IDENTITY': $sign_err" >&2
    exit 1
  fi
  if ! verify_err="$(codesign --verify --verbose=1 "$TMP_BIN" 2>&1)"; then
    echo "[starfane] error: signature verification failed on staged binary for $BIN: $verify_err" >&2
    exit 1
  fi
  mv -f "$TMP_BIN" "$REAL_BIN"
  trap - EXIT
  if ! verify_err="$(codesign --verify --verbose=1 "$REAL_BIN" 2>&1)"; then
    echo "[starfane] error: signature verification failed on $REAL_BIN: $verify_err" >&2
    exit 1
  fi
  echo "[starfane] signed $BIN with identity '$IDENTITY' (io.starfane.cli)"
else
  if ! sign_err="$(codesign --force --sign - --identifier "io.starfane.cli" "$TMP_BIN" 2>&1)"; then
    echo "[starfane] error: ad-hoc codesign failed on $BIN: $sign_err" >&2
    exit 1
  fi
  if ! verify_err="$(codesign --verify --verbose=1 "$TMP_BIN" 2>&1)"; then
    echo "[starfane] error: ad-hoc signature verification failed on $BIN: $verify_err" >&2
    exit 1
  fi
  mv -f "$TMP_BIN" "$REAL_BIN"
  trap - EXIT
  notice="[starfane] note: signed ad-hoc (TCC permissions reset on rebuild). Run ./scripts/setup-macos-codesign.sh once to pin a persistent local certificate."
  if [[ -t 2 && -z "${NO_COLOR:-}" ]]; then
    printf '\033[33m%s\033[0m\n' "$notice" >&2
  else
    printf '%s\n' "$notice" >&2
  fi
fi
