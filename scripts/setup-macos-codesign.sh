#!/usr/bin/env bash
set -euo pipefail

# One-command interactive bootstrap for a persistent local macOS Code Signing
# certificate ("Starfane Local Signer") so macOS TCC permissions (Desktop,
# Documents, Downloads, Full Disk Access) survive every starfane rebuild.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IDENTITY_NAME="${STARFANE_CODESIGN_IDENTITY:-Starfane Local Signer}"
TARGET_BIN="${1:-$HOME/.local/bin/starfane}"

usage() {
  cat <<'EOF'
Usage: ./scripts/setup-macos-codesign.sh [BINARY_PATH]

Create and trust a persistent self-signed macOS Code Signing identity
("Starfane Local Signer" or $STARFANE_CODESIGN_IDENTITY) in your login keychain,
then sign ~/.local/bin/starfane (or BINARY_PATH) with identifier io.starfane.cli.
EOF
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

if [[ $# -gt 1 ]]; then
  echo "Error: unexpected arguments (see --help)" >&2
  exit 2
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "setup-macos-codesign.sh is only needed on macOS (detected $(uname -s))."
  exit 0
fi

has_valid_identity() {
  local target="$1"
  security find-identity -v -p codesigning 2>/dev/null | /usr/bin/awk -v want="$target" '
    !/CSSMERR_/ && match($0, /[0-9]+\)[[:space:]]+[0-9A-Fa-f]+[[:space:]]+"[^"]+"/) {
      name = substr($0, RSTART, RLENGTH)
      sub(/^[^"]*"/, "", name)
      sub(/"$/, "", name)
      if (name == want) { found = 1; exit 0 }
    }
    END { exit(found ? 0 : 1) }
  '
}

has_any_identity_in_keychain() {
  local target="$1"
  security find-identity -p codesigning 2>/dev/null | /usr/bin/awk -v want="$target" '
    match($0, /[0-9]+\)[[:space:]]+[0-9A-Fa-f]+[[:space:]]+"[^"]+"/) {
      name = substr($0, RSTART, RLENGTH)
      sub(/^[^"]*"/, "", name)
      sub(/"$/, "", name)
      if (name == want) { found = 1; exit 0 }
    }
    END { exit(found ? 0 : 1) }
  '
}

resolve_login_keychain() {
  local raw=""
  raw="$(security default-keychain -d user 2>/dev/null || security default-keychain 2>/dev/null || true)"
  raw="$(printf '%s' "$raw" | head -n 1 | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' -e 's/^"//' -e 's/"$//')"
  if [[ -n "$raw" && -f "$raw" ]]; then
    printf '%s\n' "$raw"
  elif [[ -f "$HOME/Library/Keychains/login.keychain-db" ]]; then
    printf '%s\n' "$HOME/Library/Keychains/login.keychain-db"
  else
    printf '%s\n' "$HOME/Library/Keychains/login.keychain"
  fi
}

export_pkcs12() {
  local key_pem="$1"
  local cert_pem="$2"
  local out_p12="$3"
  local pass_file="$4"
  local friendly_name="$5"

  local openssl_bin="openssl"
  if ! command -v "$openssl_bin" >/dev/null 2>&1; then
    openssl_bin="/usr/bin/openssl"
  fi

  local ver_str=""
  ver_str="$("$openssl_bin" version 2>/dev/null || true)"

  # OpenSSL 3.x / 4.x defaults PKCS#12 to AES-256-CBC + PBKDF2, which macOS
  # Security.framework `security import` rejects unless `-legacy` is passed.
  # macOS `/usr/bin/openssl` (LibreSSL) and OpenSSL 1.x do NOT accept `-legacy`.
  if [[ "$ver_str" =~ ^OpenSSL[[:space:]]+([0-9]+)\. ]] && (( BASH_REMATCH[1] >= 3 )); then
    if "$openssl_bin" pkcs12 -export -legacy \
      -inkey "$key_pem" \
      -in "$cert_pem" \
      -name "$friendly_name" \
      -out "$out_p12" \
      -passout "file:${pass_file}" 2>/dev/null; then
      return 0
    fi
    if [[ -x /usr/bin/openssl ]]; then
      /usr/bin/openssl pkcs12 -export \
        -inkey "$key_pem" \
        -in "$cert_pem" \
        -name "$friendly_name" \
        -out "$out_p12" \
        -passout "file:${pass_file}"
      return 0
    fi
    # Re-run without stderr suppression to surface the exact OpenSSL error.
    "$openssl_bin" pkcs12 -export -legacy \
      -inkey "$key_pem" \
      -in "$cert_pem" \
      -name "$friendly_name" \
      -out "$out_p12" \
      -passout "file:${pass_file}"
  else
    "$openssl_bin" pkcs12 -export \
      -inkey "$key_pem" \
      -in "$cert_pem" \
      -name "$friendly_name" \
      -out "$out_p12" \
      -passout "file:${pass_file}"
  fi
}

print_manual_trust_fallback() {
  local cert_name="$1"
  local keychain_path="$2"
  cat >&2 <<EOF

[starfane] Trust authorization was cancelled or declined.
To finish trusting "${cert_name}" manually via Keychain Access GUI:
  1. Open "Keychain Access.app" -> select "login" keychain -> "Certificates".
  2. Double-click "${cert_name}" -> expand "Trust".
  3. Set "Code Signing" to "Always Trust", then close the window (confirm with Touch ID / password).
  4. Re-run: ./scripts/codesign-macos.sh "${TARGET_BIN}"
     ( Keychain file: ${keychain_path} )
EOF
}

print_post_setup_checklist() {
  local bin_display="$1"
  cat <<EOF

==> Persistent macOS code-signing is active!
One-time macOS TCC checklist (so rebuilds never prompt again):
  1. Open System Settings -> Privacy & Security -> Full Disk Access
     - Ensure BOTH your terminal app (e.g. iTerm.app) AND ${bin_display} are enabled
       (click '+' -> press Cmd+Shift+G -> paste ${bin_display}).
  2. Restart starfane and tmux once so running processes pick up the signed binary:
       ~/.local/bin/starfane service install   # or: ~/.local/bin/starfane daemon --detach --restart
       tmux kill-server                        # when convenient, after saving active pane work
  3. Verify anytime with:
       starfane doctor
EOF
}

if has_valid_identity "$IDENTITY_NAME"; then
  echo "==> Found existing valid Code Signing identity: \"$IDENTITY_NAME\""
else
  LOGIN_KEYCHAIN="$(resolve_login_keychain)"
  TMP_DIR="$(mktemp -d)"
  chmod 700 "$TMP_DIR"
  cleanup() {
    rm -rf "$TMP_DIR"
  }
  trap cleanup EXIT

  KEY_PEM="$TMP_DIR/starfane-codesign-key.pem"
  CERT_PEM="$TMP_DIR/starfane-codesign-cert.pem"
  P12_FILE="$TMP_DIR/starfane-codesign.p12"

  if has_any_identity_in_keychain "$IDENTITY_NAME" && \
     security find-certificate -c "$IDENTITY_NAME" -p "$LOGIN_KEYCHAIN" >"$CERT_PEM" 2>/dev/null && \
     [[ -s "$CERT_PEM" ]]; then
    echo "==> Found existing untrusted certificate \"$IDENTITY_NAME\" in $LOGIN_KEYCHAIN; skipping regeneration."
  else
    echo "==> Generating self-signed Code Signing certificate \"$IDENTITY_NAME\" (valid 10 years)..."
    OPENSSL_BIN="openssl"
    if ! command -v "$OPENSSL_BIN" >/dev/null 2>&1; then
      OPENSSL_BIN="/usr/bin/openssl"
    fi

    "$OPENSSL_BIN" req -x509 -newkey rsa:2048 -sha256 -days 3650 -nodes \
      -subj "/CN=${IDENTITY_NAME}" \
      -addext "basicConstraints=critical,CA:FALSE" \
      -addext "keyUsage=critical,digitalSignature" \
      -addext "extendedKeyUsage=critical,codeSigning" \
      -keyout "$KEY_PEM" \
      -out "$CERT_PEM" >/dev/null 2>&1
    chmod 600 "$KEY_PEM" "$CERT_PEM"

    P12_PASS="$("$OPENSSL_BIN" rand -hex 16)"
    PASS_FILE="$TMP_DIR/starfane-codesign.pass"
    (umask 077 && printf '%s' "$P12_PASS" > "$PASS_FILE")
    export_pkcs12 "$KEY_PEM" "$CERT_PEM" "$P12_FILE" "$PASS_FILE" "$IDENTITY_NAME"
    chmod 600 "$P12_FILE"

    echo "==> Importing \"$IDENTITY_NAME\" into login keychain ($LOGIN_KEYCHAIN)..."
    security import "$P12_FILE" \
      -k "$LOGIN_KEYCHAIN" \
      -f pkcs12 \
      -P "$P12_PASS" \
      -T /usr/bin/codesign \
      -T /usr/bin/security >/dev/null
  fi

  echo "==> Requesting macOS trust for Code Signing (confirm via Touch ID / password sheet)..."
  if ! security add-trusted-cert -d -r trustRoot -p codeSign -k "$LOGIN_KEYCHAIN" "$CERT_PEM"; then
    print_manual_trust_fallback "$IDENTITY_NAME" "$LOGIN_KEYCHAIN"
    exit 1
  fi

  if ! has_valid_identity "$IDENTITY_NAME"; then
    echo "[starfane] warning: \"$IDENTITY_NAME\" is not yet reported as valid by security find-identity." >&2
    print_manual_trust_fallback "$IDENTITY_NAME" "$LOGIN_KEYCHAIN"
    exit 1
  fi
fi

if [[ -e "$TARGET_BIN" ]]; then
  STARFANE_CODESIGN_IDENTITY="$IDENTITY_NAME" "$SCRIPT_DIR/codesign-macos.sh" "$TARGET_BIN"
else
  echo "==> Note: $TARGET_BIN does not exist yet; future deploy/install runs will sign it automatically."
fi

print_post_setup_checklist "$TARGET_BIN"
