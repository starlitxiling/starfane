#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

HOST="${STARFANE_BUILD_HOST:-mac-xiling}"
REMOTE_DIR="${STARFANE_BUILD_DIR:-.cache/starfane-build/workspace}"
INSTALL_PATH="${STARFANE_INSTALL_PATH:-$HOME/.local/bin/starfane}"

usage() {
  cat <<'EOF'
Usage: ./scripts/remote-build.sh [GLOBAL_OPTIONS] <COMMAND> [ARGS...]

Offload Rust lint/test/build work to a remote host over SSH + rsync while keeping
local `target/` empty.

Global options (before command):
  -H, --host <ssh_host>       Remote SSH host (default: $STARFANE_BUILD_HOST or mac-xiling)
      --remote-dir <dir>      Remote build workspace (default: .cache/starfane-build/workspace)
      --install-path <path>   Local binary install path (default: ~/.local/bin/starfane)
  -h, --help                  Show this help message

Commands:
  sync                        Sync local workspace to remote host
  check                       Sync + JS syntax check, cargo fmt --check, and cargo clippy
  test [cargo test args...]   Sync + cargo test (defaults to: --workspace)
  verify                      Sync + JS check + fmt + clippy + cargo test --workspace
  build [OPTIONS]             Sync + build binary cleanly on remote host
    --release                 Build optimized release binary (default)
    --release-fast            Build incremental release-fast binary
    --install                 Download & atomically install binary to --install-path
    --out <path>              Download & atomically write binary to <path>
    --restart                 Restart local LaunchAgent/daemon after install
  deploy                      Shorthand for: build --release --install --restart
  deploy-fast                 Shorthand for: build --release-fast --install --restart
  clean-remote                Run cargo clean in the remote workspace
  clean-local                 Safely clean local target/ (if --install-path is standalone)
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -H|--host)
      [[ $# -ge 2 ]] || { echo "Missing value for $1" >&2; exit 2; }
      HOST="$2"
      shift 2
      ;;
    --remote-dir)
      [[ $# -ge 2 ]] || { echo "Missing value for $1" >&2; exit 2; }
      REMOTE_DIR="$2"
      shift 2
      ;;
    --install-path)
      [[ $# -ge 2 ]] || { echo "Missing value for $1" >&2; exit 2; }
      INSTALL_PATH="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "Unknown global option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      break
      ;;
  esac
done

[[ $# -ge 1 ]] || { usage >&2; exit 2; }
CMD="$1"
shift

CM_DIR="$HOME/.local/state/starfane/ssh-cm"
mkdir -p "$CM_DIR"
if command -v shasum >/dev/null 2>&1; then
  HOST_TAG="$(printf '%s' "$HOST" | shasum -a 256 | cut -c1-10)"
else
  HOST_TAG="$(printf '%s' "$HOST" | cksum | awk '{print $1}')"
fi
CM_SOCK="$CM_DIR/rb-${HOST_TAG}.sock"
if [[ $(( ${#CM_SOCK} + 18 )) -ge 104 ]]; then
  CM_DIR="/tmp/starfane-ssh-cm-$UID"
  mkdir -p "$CM_DIR"
  CM_SOCK="$CM_DIR/rb-${HOST_TAG}.sock"
fi

SSH_OPTS=(
  -o ControlMaster=auto
  -o ControlPersist=600
  -o "ControlPath=$CM_SOCK"
  -o BatchMode=yes
  -o ConnectionAttempts=1
  -o ConnectTimeout=8
  -o ServerAliveInterval=15
  -o ServerAliveCountMax=3
  -o TCPKeepAlive=yes
)

RSYNC_SSH="ssh -o ControlMaster=auto -o ControlPersist=600 -o ControlPath=$CM_SOCK -o BatchMode=yes -o ConnectionAttempts=1 -o ConnectTimeout=8 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o TCPKeepAlive=yes"

remote_resolve_dir_sh='case "$1" in /*) RDIR="$1" ;; ~/*) RDIR="$HOME/${1#~/}" ;; *) RDIR="$HOME/$1" ;; esac'

remote_exec() {
  local inner="$1"
  ssh "${SSH_OPTS[@]}" "$HOST" bash -s -- "$REMOTE_DIR" <<EOF
set -euo pipefail
$remote_resolve_dir_sh
export PATH="\$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:\$PATH"
export LANG="\${LANG:-en_US.UTF-8}"
export LC_CTYPE="\${LC_CTYPE:-UTF-8}"
mkdir -p "\$RDIR"
cd "\$RDIR"
$inner
EOF
}

sync_repo() {
  echo "==> Syncing repository to $HOST:$REMOTE_DIR ..."
  remote_exec ":"
  rsync -az --delete --human-readable \
    -e "$RSYNC_SSH" \
    --exclude '.git/' \
    --exclude 'target/' \
    --exclude '.DS_Store' \
    --exclude 'node_modules/' \
    --exclude 'dist/' \
    --exclude '*.log' \
    --exclude '.swarm/' \
    "$REPO_ROOT/" "$HOST:$REMOTE_DIR/"
}

run_check_remote() {
  echo "==> Running JS check, cargo fmt, and cargo clippy on $HOST ..."
  remote_exec '
for f in web/js/*.js web/app.js; do
  node --check "$f" || exit 1
done
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
'
}

run_test_remote() {
  local -a test_args=("$@")
  if [[ ${#test_args[@]} -eq 0 ]]; then
    test_args=(--workspace)
  fi
  local quoted_args=""
  local arg
  for arg in "${test_args[@]}"; do
    quoted_args+=" $(printf '%q' "$arg")"
  done
  echo "==> Running cargo test${quoted_args} on $HOST ..."
  remote_exec "cargo test${quoted_args}"
}

install_from_remote() {
  local profile_dir="$1"
  local dest="$2"
  local dest_dir tmp_bin remote_path
  dest_dir="$(dirname "$dest")"
  mkdir -p "$dest_dir"
  tmp_bin="$dest_dir/.$(basename "$dest").tmp.$$"
  trap 'rm -f "$tmp_bin"' RETURN

  remote_path="$(remote_exec "printf '%s\n' \"\$RDIR/target/$profile_dir/starfane\"")"
  echo "==> Downloading binary from $HOST:$remote_path ..."
  scp -q "${SSH_OPTS[@]}" "$HOST:$remote_path" "$tmp_bin"
  chmod 755 "$tmp_bin"
  "$tmp_bin" --version >/dev/null
  mv -f "$tmp_bin" "$dest"
  trap - RETURN
  "$REPO_ROOT/scripts/codesign-macos.sh" "$dest"
  echo "==> Installed standalone binary: $dest ($("$dest" --version))"
}

restart_local_service() {
  local bin_path="$1"
  local plist="$HOME/Library/LaunchAgents/io.starfane.daemon.plist"
  if [[ "$(uname -s)" == "Darwin" && -f "$plist" ]]; then
    echo "==> Reloading macOS LaunchAgent via $bin_path service install ..."
    "$bin_path" service install
  else
    echo "==> Restarting daemon via $bin_path daemon --detach --restart ..."
    "$bin_path" daemon --detach --restart
  fi
}

cmd_build() {
  local profile="release"
  local profile_dir="release"
  local do_install=0
  local do_restart=0
  local out_path=""

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --release)
        profile="release"
        profile_dir="release"
        shift
        ;;
      --release-fast)
        profile="release-fast"
        profile_dir="release-fast"
        shift
        ;;
      --install)
        do_install=1
        shift
        ;;
      --restart)
        do_restart=1
        shift
        ;;
      --out)
        [[ $# -ge 2 ]] || { echo "Missing value for --out" >&2; exit 2; }
        out_path="$2"
        shift 2
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        echo "Unknown build option: $1" >&2
        exit 2
        ;;
    esac
  done

  sync_repo
  if [[ "$profile" == "release" ]]; then
    echo "==> Building release binary on $HOST ..."
    remote_exec "cargo build --release --bin starfane"
  else
    echo "==> Building release-fast binary on $HOST ..."
    remote_exec "cargo build --profile release-fast --bin starfane"
  fi

  if [[ "$do_install" -eq 1 ]]; then
    install_from_remote "$profile_dir" "$INSTALL_PATH"
  fi
  if [[ -n "$out_path" ]]; then
    install_from_remote "$profile_dir" "$out_path"
  fi
  if [[ "$do_restart" -eq 1 ]]; then
    restart_local_service "$INSTALL_PATH"
  fi
}

cmd_clean_local() {
  local resolved_install=""
  local target_dir="$REPO_ROOT/target"
  if [[ -L "$INSTALL_PATH" ]]; then
    resolved_install="$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$INSTALL_PATH")"
    if [[ "$resolved_install" == "$target_dir"/* || "$(readlink "$INSTALL_PATH")" == *"/target/"* ]]; then
      echo "Refusing to clean local target/: $INSTALL_PATH is still a symlink to $resolved_install" >&2
      echo "Run './scripts/remote-build.sh deploy' or './scripts/install-from-ci.sh' first." >&2
      exit 1
    fi
  fi

  echo "==> Cleaning local cargo target directory ..."
  (cd "$REPO_ROOT" && cargo clean)
  df -h / /System/Volumes/Data
}

case "$CMD" in
  sync)
    sync_repo
    ;;
  check)
    sync_repo
    run_check_remote
    ;;
  test)
    sync_repo
    run_test_remote "$@"
    ;;
  verify)
    sync_repo
    run_check_remote
    run_test_remote --workspace
    ;;
  build)
    cmd_build "$@"
    ;;
  deploy)
    cmd_build --release --install --restart "$@"
    ;;
  deploy-fast)
    cmd_build --release-fast --install --restart "$@"
    ;;
  clean-remote)
    echo "==> Cleaning remote target/ on $HOST:$REMOTE_DIR ..."
    remote_exec "cargo clean"
    ;;
  clean-local)
    cmd_clean_local
    ;;
  *)
    echo "Unknown command: $CMD" >&2
    usage >&2
    exit 2
    ;;
esac
