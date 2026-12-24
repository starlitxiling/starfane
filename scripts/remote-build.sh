#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

HOST="${STARFANE_BUILD_HOST:-mac-xiling}"
REMOTE_DIR="${STARFANE_BUILD_DIR:-.cache/starfane-build/workspace}"
INSTALL_PATH="${STARFANE_INSTALL_PATH:-$HOME/.local/bin/starfane}"
AUTO_PRUNE="${STARFANE_REMOTE_AUTO_PRUNE:-1}"
TARGET_MAX_MB="${STARFANE_REMOTE_TARGET_MAX_MB:-3072}"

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
  prune-remote                Prune stale target/ artifacts, old hashes, and incremental caches
  disk-remote                 Show remote target/ and filesystem disk usage
  clean-remote                Run cargo clean in the remote workspace
  clean-local                 Safely clean local target/ (if --install-path is standalone)

Environment knobs:
  STARFANE_REMOTE_AUTO_PRUNE=1|0        Auto-prune stale target/ artifacts after builds (default: 1)
  STARFANE_REMOTE_TARGET_MAX_MB=3072    Soft cap for remote target/ before trimming inactive profiles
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
export CARGO_INCREMENTAL="\${CARGO_INCREMENTAL:-0}"
mkdir -p "\$RDIR"
cd "\$RDIR"
$inner
EOF
}

prune_remote_target() {
  local mode="${1:-general}"
  local keep_profile="${2:-}"
  if [[ "$AUTO_PRUNE" != "1" && "$mode" != "manual" ]]; then
    return 0
  fi
  remote_exec "
STARFANE_PRUNE_MODE=$(printf '%q' "$mode")
STARFANE_KEEP_PROFILE=$(printf '%q' "$keep_profile")
STARFANE_TARGET_MAX_MB=$(printf '%q' "$TARGET_MAX_MB")
python3 - \"\$STARFANE_PRUNE_MODE\" \"\$STARFANE_KEEP_PROFILE\" \"\$STARFANE_TARGET_MAX_MB\" <<'PY'
import glob, os, re, shutil, sys, time

mode = sys.argv[1]
keep_profile = sys.argv[2]
max_mb = int(sys.argv[3]) if sys.argv[3].isdigit() else 3072
target = 'target'
if not os.path.isdir(target):
    print('==> Remote target/: empty (0B)')
    sys.exit(0)

removed_bytes = 0
removed_files = 0

def rm_path(p):
    global removed_bytes, removed_files
    try:
        if os.path.islink(p) or os.path.isfile(p):
            try:
                removed_bytes += os.lstat(p).st_size
            except OSError:
                pass
            os.unlink(p)
            removed_files += 1
        elif os.path.isdir(p):
            for root, dirs, files in os.walk(p, topdown=False):
                for fn in files:
                    fp = os.path.join(root, fn)
                    try:
                        removed_bytes += os.lstat(fp).st_size
                        os.unlink(fp)
                        removed_files += 1
                    except OSError:
                        pass
                for dn in dirs:
                    dp = os.path.join(root, dn)
                    try:
                        if os.path.islink(dp):
                            os.unlink(dp)
                        else:
                            os.rmdir(dp)
                    except OSError:
                        pass
            try:
                os.rmdir(p)
            except OSError:
                pass
    except OSError:
        pass

def dir_size_bytes(path):
    total = 0
    for root, _, files in os.walk(path):
        for fn in files:
            try:
                total += os.lstat(os.path.join(root, fn)).st_size
            except OSError:
                pass
    return total

# 1. Always remove incremental caches and macOS .dSYM bundles across all profiles.
for p in glob.glob(os.path.join(target, '*', 'incremental')):
    rm_path(p)
for p in glob.glob(os.path.join(target, '*', 'deps', '*.dSYM')):
    rm_path(p)
for p in glob.glob(os.path.join(target, '*', '*.dSYM')):
    rm_path(p)

# 2. Avoid keeping competing release profiles side-by-side.
if keep_profile == 'release' and os.path.isdir(os.path.join(target, 'release-fast')):
    rm_path(os.path.join(target, 'release-fast'))
elif keep_profile == 'release-fast' and os.path.isdir(os.path.join(target, 'release')):
    rm_path(os.path.join(target, 'release'))

# Collect workspace crate stems & integration test binary stems.
ws_stems = {'starfane', 'libstarfane', 'fake_agent', 'libfake_agent'}
for mf in glob.glob('crates/*/Cargo.toml') + glob.glob('bin/*/Cargo.toml') + glob.glob('tools/*/Cargo.toml'):
    try:
        txt = open(mf, 'r', encoding='utf-8').read()
    except OSError:
        continue
    m = re.search(r'^\s*name\s*=\s*\"([^\"]+)\"', txt, re.M)
    if m:
        stem = m.group(1).replace('-', '_')
        ws_stems.add(stem)
        ws_stems.add('lib' + stem)

test_stems = set()
for tf in glob.glob('crates/*/tests/*.rs') + glob.glob('bin/*/tests/*.rs'):
    stem = os.path.splitext(os.path.basename(tf))[0].replace('-', '_')
    test_stems.add(stem)
    ws_stems.add(stem)

hash_re = re.compile(r'^(.+?)-([0-9a-f]{16})(\..+)?$')

# 3. Inside every target/<profile>/deps/, keep only the newest hash for workspace crates/tests,
#    and after test/verify runs, drop ephemeral compiled test executables (each 20-50MB).
for deps_dir in glob.glob(os.path.join(target, '*', 'deps')):
    profile = os.path.basename(os.path.dirname(deps_dir))
    groups = {}
    try:
        entries = list(os.scandir(deps_dir))
    except OSError:
        continue
    for ent in entries:
        m = hash_re.match(ent.name)
        if not m:
            continue
        stem, h, ext = m.group(1), m.group(2), m.group(3) or ''
        # Drop ephemeral test executables after test/verify/manual runs to reclaim hundreds of MB.
        if mode in ('test', 'verify', 'manual') and profile == 'debug' and ext == '':
            if stem in test_stems or stem in ws_stems:
                rm_path(ent.path)
                continue
        if stem in ws_stems:
            try:
                mt = ent.stat(follow_symlinks=False).st_mtime
            except OSError:
                mt = 0
            groups.setdefault((stem, ext), []).append((mt, h, ent.path))

    for (_, _), items in groups.items():
        if len(items) <= 1:
            continue
        items.sort(key=lambda x: x[0], reverse=True)
        keep_hash = items[0][1]
        for _, h, p in items[1:]:
            if h != keep_hash:
                rm_path(p)

# 4. Prune old workspace fingerprint directories.
for fp_dir in glob.glob(os.path.join(target, '*', '.fingerprint')):
    groups = {}
    try:
        entries = list(os.scandir(fp_dir))
    except OSError:
        continue
    for ent in entries:
        if not ent.is_dir(follow_symlinks=False):
            continue
        m = re.match(r'^(.+?)-([0-9a-f]{16})$', ent.name)
        if not m:
            continue
        stem = m.group(1).replace('-', '_')
        if stem in ws_stems or ('lib' + stem) in ws_stems:
            try:
                mt = ent.stat(follow_symlinks=False).st_mtime
            except OSError:
                mt = 0
            groups.setdefault(stem, []).append((mt, ent.path))
    for _, items in groups.items():
        if len(items) <= 2:
            continue
        items.sort(key=lambda x: x[0], reverse=True)
        for _, p in items[2:]:
            rm_path(p)

# 5. Soft ceiling enforcement: if target/ still exceeds max_mb, drop inactive profile(s).
size_now = dir_size_bytes(target)
max_bytes = max_mb * 1024 * 1024
if size_now > max_bytes:
    if keep_profile in ('release', 'release-fast'):
        dbg = os.path.join(target, 'debug')
        if os.path.isdir(dbg):
            rm_path(dbg)
            size_now = dir_size_bytes(target)
    elif mode in ('check', 'test', 'verify'):
        for p in ('release-fast', 'release'):
            dp = os.path.join(target, p)
            if os.path.isdir(dp):
                rm_path(dp)
                size_now = dir_size_bytes(target)
                if size_now <= max_bytes:
                    break

def fmt_sz(b):
    for unit in ('B', 'KiB', 'MiB', 'GiB'):
        if b < 1024.0 or unit == 'GiB':
            return f'{b:.1f} {unit}' if unit != 'B' else f'{b} B'
        b /= 1024.0

print(f'==> Remote target/ after prune: {fmt_sz(size_now)} (reclaimed {fmt_sz(removed_bytes)}, {removed_files} files)')
PY
df -h / | awk 'NR==2 {printf \"==> Remote / free: %s (%s used)\\n\", \$4, \$5}'
"
}

show_remote_disk() {
  remote_exec '
if [ -d target ]; then
  du -sh target target/* 2>/dev/null || true
else
  echo "target/: (absent)"
fi
df -h /
'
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
  "$REPO_ROOT/scripts/codesign-macos.sh" "$tmp_bin"
  "$tmp_bin" --version >/dev/null
  mv -f "$tmp_bin" "$dest"
  trap - RETURN
  echo "==> Installed standalone binary: $dest ($("$dest" --version))"
}

restart_local_service() {
  local bin_path="$1"
  local plist="$HOME/Library/LaunchAgents/io.starfane.daemon.plist"
  if [[ "$(uname -s)" == "Darwin" && -f "$plist" ]]; then
    if "$bin_path" service --help 2>/dev/null | grep -qE '(^|[[:space:]])restart([[:space:]]|$)'; then
      echo "==> Restarting macOS LaunchAgent via $bin_path service restart ..."
      "$bin_path" service restart
    else
      echo "==> Reloading macOS LaunchAgent via $bin_path service install (legacy binary) ..."
      "$bin_path" service install
    fi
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
  prune_remote_target "build" "$profile_dir"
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
    prune_remote_target "check" ""
    ;;
  test)
    sync_repo
    run_test_remote "$@"
    prune_remote_target "test" ""
    ;;
  verify)
    sync_repo
    run_check_remote
    run_test_remote --workspace
    prune_remote_target "verify" ""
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
  prune-remote)
    prune_remote_target "manual" ""
    ;;
  disk-remote)
    show_remote_disk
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
