#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

REPO=""
BRANCH="main"
WORKFLOW="ci.yml"
RUN_ID=""
WAIT_RUN=0
ARTIFACT=""
DEST="$HOME/.local/bin/starfane"
RESTART=1

usage() {
  cat <<'EOF'
Usage: ./scripts/install-from-ci.sh [OPTIONS]

Download a verified starfane binary built by GitHub Actions CI, install it
standalone to ~/.local/bin/starfane (without touching local target/), and
optionally reload the local daemon / LaunchAgent.

Options:
  --repo <owner/repo>   GitHub repository (auto-detected from origin / gh)
  --branch <branch>     Branch name for latest run lookup (default: main)
  --workflow <file>     Workflow file name (default: ci.yml)
  --run-id <id>         Download from a specific GitHub Actions run ID
  --wait                Wait if the latest workflow run is still in progress
  --artifact <name>     Artifact name (default: starfane-aarch64-apple-darwin on Darwin arm64)
  --dest <path>         Destination binary path (default: ~/.local/bin/starfane)
  --no-restart          Install binary only without restarting LaunchAgent/daemon
  -h, --help            Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo)
      [[ $# -ge 2 ]] || { echo "Missing value for --repo" >&2; exit 2; }
      REPO="$2"
      shift 2
      ;;
    --branch)
      [[ $# -ge 2 ]] || { echo "Missing value for --branch" >&2; exit 2; }
      BRANCH="$2"
      shift 2
      ;;
    --workflow)
      [[ $# -ge 2 ]] || { echo "Missing value for --workflow" >&2; exit 2; }
      WORKFLOW="$2"
      shift 2
      ;;
    --run-id)
      [[ $# -ge 2 ]] || { echo "Missing value for --run-id" >&2; exit 2; }
      RUN_ID="$2"
      shift 2
      ;;
    --wait)
      WAIT_RUN=1
      shift
      ;;
    --artifact)
      [[ $# -ge 2 ]] || { echo "Missing value for --artifact" >&2; exit 2; }
      ARTIFACT="$2"
      shift 2
      ;;
    --dest)
      [[ $# -ge 2 ]] || { echo "Missing value for --dest" >&2; exit 2; }
      DEST="$2"
      shift 2
      ;;
    --no-restart)
      RESTART=0
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

command -v gh >/dev/null 2>&1 || {
  echo "Error: GitHub CLI ('gh') is required." >&2
  exit 1
}

if [[ -z "$ARTIFACT" ]]; then
  os="$(uname -s)"
  arch="$(uname -m)"
  if [[ "$os" == "Darwin" && "$arch" == "arm64" ]]; then
    ARTIFACT="starfane-aarch64-apple-darwin"
  else
    echo "Error: Unsupported host ${os}/${arch} for default CI artifact; pass --artifact explicitly." >&2
    exit 1
  fi
fi

if [[ -z "$REPO" ]]; then
  REPO="$(cd "$REPO_ROOT" && gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)"
fi
if [[ -z "$REPO" ]]; then
  origin_url="$(cd "$REPO_ROOT" && git remote get-url origin 2>/dev/null || true)"
  if [[ "$origin_url" =~ github\.com[:/]([^/]+/[^/.]+)(\.git)?$ ]]; then
    REPO="${BASH_REMATCH[1]}"
  fi
fi
[[ -n "$REPO" ]] || {
  echo "Error: Could not detect GitHub repository. Pass --repo <owner/repo>." >&2
  exit 1
}

if [[ -z "$RUN_ID" ]]; then
  if [[ "$WAIT_RUN" -eq 1 ]]; then
    RUN_ID="$(gh run list --repo "$REPO" --workflow "$WORKFLOW" --branch "$BRANCH" --limit 1 --json databaseId -q '.[0].databaseId')"
  else
    RUN_ID="$(gh run list --repo "$REPO" --workflow "$WORKFLOW" --branch "$BRANCH" --status success --limit 1 --json databaseId -q '.[0].databaseId')"
  fi
fi

[[ -n "$RUN_ID" && "$RUN_ID" != "null" ]] || {
  echo "Error: No matching workflow run found for $REPO ($WORKFLOW on branch $BRANCH)." >&2
  exit 1
}

if [[ "$WAIT_RUN" -eq 1 ]]; then
  run_status="$(gh run view "$RUN_ID" --repo "$REPO" --json status -q .status)"
  if [[ "$run_status" != "completed" ]]; then
    echo "==> Waiting for workflow run $RUN_ID to complete..."
    gh run watch "$RUN_ID" --repo "$REPO" --exit-status
  fi
fi

run_meta="$(gh run view "$RUN_ID" --repo "$REPO" --json conclusion,headSha,url -q '[.conclusion, .headSha, .url] | @tsv')"
IFS=$'\t' read -r run_conclusion run_sha run_url <<< "$run_meta"
if [[ "$run_conclusion" != "success" ]]; then
  echo "Error: Workflow run $RUN_ID did not succeed (conclusion=$run_conclusion): $run_url" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
TMP_BIN=""
cleanup() {
  rm -rf "$TMP_DIR"
  [[ -z "$TMP_BIN" ]] || rm -f "$TMP_BIN"
}
trap cleanup EXIT

echo "==> Downloading artifact '$ARTIFACT' from run $RUN_ID ($run_sha)..."
gh run download "$RUN_ID" --repo "$REPO" --name "$ARTIFACT" --dir "$TMP_DIR"

ARCHIVE="${ARTIFACT}.tar.gz"
SHA_FILE="${ARCHIVE}.sha256"
if [[ ! -f "$TMP_DIR/$ARCHIVE" || ! -f "$TMP_DIR/$SHA_FILE" ]]; then
  echo "Error: Expected $ARCHIVE and $SHA_FILE in downloaded artifact." >&2
  ls -la "$TMP_DIR" >&2
  exit 1
fi

echo "==> Verifying SHA256 checksum..."
(
  cd "$TMP_DIR"
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -c "$SHA_FILE"
  else
    sha256sum -c "$SHA_FILE"
  fi
  tar -xzf "$ARCHIVE"
)

BIN_SRC="$TMP_DIR/starfane"
COMMIT_TXT="$TMP_DIR/commit.txt"
[[ -f "$BIN_SRC" ]] || {
  echo "Error: Archive did not contain 'starfane' binary." >&2
  exit 1
}
if [[ -f "$COMMIT_TXT" ]]; then
  echo "==> Artifact provenance:"
  sed 's/^/    /' "$COMMIT_TXT"
fi

DEST_DIR="$(dirname "$DEST")"
mkdir -p "$DEST_DIR"
TMP_BIN="$DEST_DIR/.$(basename "$DEST").ci.$$"
cp "$BIN_SRC" "$TMP_BIN"
chmod 755 "$TMP_BIN"
"$SCRIPT_DIR/codesign-macos.sh" "$TMP_BIN"
"$TMP_BIN" --version >/dev/null
mv -f "$TMP_BIN" "$DEST"
TMP_BIN=""
echo "==> Installed standalone binary: $DEST ($("$DEST" --version))"
echo "    CI run: $run_url"

if [[ "$RESTART" -eq 1 ]]; then
  plist="$HOME/Library/LaunchAgents/io.starfane.daemon.plist"
  if [[ "$(uname -s)" == "Darwin" && -f "$plist" ]]; then
    if "$DEST" service --help 2>/dev/null | grep -qE '(^|[[:space:]])restart([[:space:]]|$)'; then
      echo "==> Restarting macOS LaunchAgent via $DEST service restart ..."
      "$DEST" service restart
    else
      echo "==> Reloading macOS LaunchAgent via $DEST service install (legacy binary) ..."
      "$DEST" service install
    fi
  else
    echo "==> Restarting daemon via $DEST daemon --detach --restart ..."
    "$DEST" daemon --detach --restart
  fi
fi
