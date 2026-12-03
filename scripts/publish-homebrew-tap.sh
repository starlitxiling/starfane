#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

TAP_REPO="starlitxiling/homebrew-tap"
FORMULA_SRC="$REPO_ROOT/Formula/starfane.rb"
BRANCH="main"
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: ./scripts/publish-homebrew-tap.sh [OPTIONS]

Idempotently create (if missing) and sync Formula/starfane.rb + README.md to
the GitHub Homebrew Tap repository (default: starlitxiling/homebrew-tap) so
`brew install starlitxiling/tap/starfane` works out of the box.

Environment:
  HOMEBREW_TAP_TOKEN   Optional GitHub PAT with write access to starlitxiling/homebrew-tap
                       (falls back to GH_TOKEN / local `gh auth` credentials).

Options:
  --tap-repo <owner/repo>   Target tap repository (default: starlitxiling/homebrew-tap)
  --formula <path>          Source starfane.rb path (default: Formula/starfane.rb)
  --branch <name>           Target git branch (default: main)
  --dry-run                 Validate formula and prepare staged repo without touching GitHub
  -h, --help                Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --tap-repo)
      [[ $# -ge 2 ]] || { echo "Missing value for --tap-repo" >&2; exit 2; }
      TAP_REPO="$2"
      shift 2
      ;;
    --formula)
      [[ $# -ge 2 ]] || { echo "Missing value for --formula" >&2; exit 2; }
      FORMULA_SRC="$2"
      shift 2
      ;;
    --branch)
      [[ $# -ge 2 ]] || { echo "Missing value for --branch" >&2; exit 2; }
      BRANCH="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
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

[[ -f "$FORMULA_SRC" ]] || {
  echo "Error: Formula file not found at $FORMULA_SRC" >&2
  exit 1
}

if command -v ruby >/dev/null 2>&1; then
  ruby -c "$FORMULA_SRC" >/dev/null
fi

VERSION="$(sed -n 's/^[[:space:]]*version[[:space:]]*"\([^"]*\)".*/\1/p' "$FORMULA_SRC" | head -n 1)"
[[ -n "$VERSION" ]] || {
  echo "Error: Could not extract version from $FORMULA_SRC" >&2
  exit 1
}

TAP_OWNER="${TAP_REPO%%/*}"
TAP_NAME="${TAP_REPO#*/}"
TAP_SHORT="${TAP_NAME#homebrew-}"
BREW_SPEC="${TAP_OWNER}/${TAP_SHORT}/starfane"

render_tap_readme() {
  local dest="$1"
  cat >"$dest" <<EOF
# ${TAP_REPO}

Official [Homebrew](https://brew.sh) tap for **[starfane](https://github.com/starlitxiling/starfane)** — a single-binary Rust control plane and embedded Web console for terminal coding agents (\`claude\`, \`codex\`, \`agy\`, and custom external CLIs) across \`tmux\`, \`zellij\`, and federated remote hosts.

## Install

\`\`\`bash
brew install ${BREW_SPEC}
\`\`\`

Or tap first, then install:

\`\`\`bash
brew tap ${TAP_OWNER}/${TAP_SHORT}
brew install starfane
\`\`\`

## Background Service

Start the control-plane daemon via Homebrew Services (or \`starfane service install\`):

\`\`\`bash
brew services start starfane
\`\`\`

## Upgrade

\`\`\`bash
brew update
brew upgrade ${BREW_SPEC}
\`\`\`

## Documentation

- Main repository: <https://github.com/starlitxiling/starfane>
- Latest formula version: \`v${VERSION}\`
EOF
}

TMP_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

STAGE_DIR="$TMP_DIR/tap"

if [[ "$DRY_RUN" -eq 1 ]]; then
  mkdir -p "$STAGE_DIR/Formula"
  git -C "$STAGE_DIR" init -q -b "$BRANCH"
  cp "$FORMULA_SRC" "$STAGE_DIR/Formula/starfane.rb"
  render_tap_readme "$STAGE_DIR/README.md"
  echo "==> [dry-run] Validated Formula/starfane.rb (v${VERSION}) and staged ${TAP_REPO} (${BREW_SPEC})"
  ls -la "$STAGE_DIR" "$STAGE_DIR/Formula"
  exit 0
fi

command -v gh >/dev/null 2>&1 || {
  echo "Error: GitHub CLI ('gh') is required." >&2
  exit 1
}
command -v git >/dev/null 2>&1 || {
  echo "Error: 'git' is required." >&2
  exit 1
}

AUTH_TOKEN="${HOMEBREW_TAP_TOKEN:-${GH_TOKEN:-}}"
if [[ -n "${HOMEBREW_TAP_TOKEN:-}" ]]; then
  export GH_TOKEN="$HOMEBREW_TAP_TOKEN"
fi

if ! gh repo view "$TAP_REPO" >/dev/null 2>&1; then
  echo "==> Creating public Homebrew Tap repository ${TAP_REPO} ..."
  gh repo create "$TAP_REPO" \
    --public \
    --description "Official Homebrew Tap for starfane (${BREW_SPEC})" \
    --homepage "https://github.com/starlitxiling/starfane"
fi

REMOTE_URL="https://github.com/${TAP_REPO}.git"
GIT_AUTH_ARGS=()
if [[ -n "$AUTH_TOKEN" ]]; then
  BASIC_B64="$(printf 'x-access-token:%s' "$AUTH_TOKEN" | base64 | tr -d '\r\n')"
  GIT_AUTH_ARGS=(-c "http.https://github.com/.extraheader=AUTHORIZATION: basic ${BASIC_B64}")
fi

echo "==> Fetching ${TAP_REPO} (${BRANCH}) ..."
mkdir -p "$STAGE_DIR"
git -C "$STAGE_DIR" init -q -b "$BRANCH"
git -C "$STAGE_DIR" remote add origin "$REMOTE_URL"

if [[ ${#GIT_AUTH_ARGS[@]} -gt 0 ]]; then
  if git "${GIT_AUTH_ARGS[@]}" -C "$STAGE_DIR" ls-remote --exit-code --heads origin "$BRANCH" >/dev/null 2>&1; then
    git "${GIT_AUTH_ARGS[@]}" -C "$STAGE_DIR" fetch --depth=1 origin "$BRANCH"
    git -C "$STAGE_DIR" checkout -q -B "$BRANCH" FETCH_HEAD
  fi
else
  if gh repo clone "$TAP_REPO" "$TMP_DIR/cloned" -- --depth=1 --branch "$BRANCH" >/dev/null 2>&1; then
    rm -rf "$STAGE_DIR"
    mv "$TMP_DIR/cloned" "$STAGE_DIR"
  elif git -C "$STAGE_DIR" ls-remote --exit-code --heads origin "$BRANCH" >/dev/null 2>&1; then
    git -C "$STAGE_DIR" fetch --depth=1 origin "$BRANCH"
    git -C "$STAGE_DIR" checkout -q -B "$BRANCH" FETCH_HEAD
  fi
fi

mkdir -p "$STAGE_DIR/Formula"
cp "$FORMULA_SRC" "$STAGE_DIR/Formula/starfane.rb"
render_tap_readme "$STAGE_DIR/README.md"

git -C "$STAGE_DIR" add Formula/starfane.rb README.md
if [[ -z "$(git -C "$STAGE_DIR" status --porcelain)" ]]; then
  echo "==> ${TAP_REPO} is already up to date at starfane v${VERSION}."
  exit 0
fi

git -C "$STAGE_DIR" -c user.name="starfane-release-bot" -c user.email="noreply@github.com" \
  commit -m "chore(formula): starfane v${VERSION}"

echo "==> Pushing Formula/starfane.rb (v${VERSION}) to ${TAP_REPO}@${BRANCH} ..."
if [[ ${#GIT_AUTH_ARGS[@]} -gt 0 ]]; then
  git "${GIT_AUTH_ARGS[@]}" -C "$STAGE_DIR" push -u origin "HEAD:${BRANCH}"
else
  gh auth setup-git --hostname github.com >/dev/null 2>&1 || true
  git -C "$STAGE_DIR" push -u origin "HEAD:${BRANCH}"
fi

echo "==> Published ${BREW_SPEC} (v${VERSION}) to https://github.com/${TAP_REPO}"
