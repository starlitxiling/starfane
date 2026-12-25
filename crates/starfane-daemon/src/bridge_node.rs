//! Transport-agnostic `NodeKind::Bridge` remote host provider (`[[nodes]]` `kind = "bridge"`).
//!
//! Enables zero-install remote `tmux` / `zellij` session discovery, 7-point gate input injection,
//! suspend/wake, remote file preview, and verified file staging/fetching over arbitrary command
//! bridges:
//! - Consumer remote-desktop relays / port-forwards (`ToDesk`, `向日葵 Sunlogin`, `UU远程`)
//! - Reverse / zero-trust tunnels (`cloudflared access ssh`, `frp`, bastion wrappers)
//! - Custom POSIX shell relay scripts (`exec_cmd = ["my-bridge", "--host", "box", "{cmd}"]`)
//!
//! Security invariants:
//! - Local Hub commands (`exec_cmd`, `push_cmd`, `pull_cmd`) are ALWAYS spawned directly via
//!   `Command::new(&argv[0]).args(&argv[1..])` — never interpolated into a local shell.
//! - Remote scripts are wrapped in `/bin/sh -c <ssh_universal_quote>` so arbitrary login shells
//!   (`sh`, `bash`, `zsh`, `fish`, `csh`) execute the exact POSIX script without re-expanding `$`.
//! - When `push_cmd` / `pull_cmd` are omitted, file staging and fetching fall back to chunked
//!   Base64 over `exec_cmd` with strict byte-size caps (`<= 4 MiB`) and FIPS 180-4 SHA-256
//!   end-to-end verification (never relying on 8-bit-clean `stdin`).

use crate::config::{NodeConfig, NotifyOwnership, TeamConfig};
use crate::core::metrics::parse_codex_default_effort_toml;
use crate::core::transcript::{TranscriptIndexCache, TranscriptQuery, TranscriptResponse};
use crate::core::util::sanitize_line;
use crate::nodes::{
    build_compound_discover_script_v3, build_remote_bare_interactive_cmd,
    build_remote_dsh_probe_script, build_remote_quota_script, build_remote_respawn_pane_script,
    build_remote_session_file_read_script, build_remote_spawn_resumed_window_script,
    dsh_bridge_rel_path, encode_base64, fnv1a_64, has_codex_mcp_env_vars_arg, hash_tail,
    is_ssh_transport_tmux_error, parse_capture_pane_output, parse_remote_dsh_probe_output,
    parse_remote_file_read_output, parse_remote_quota_script_output,
    parse_remote_session_file_read_output, parse_remote_spawn_out, parse_spawn_preflight_output,
    parse_ssh_compound_v3_output, parse_ssh_watch_probe,
    parse_zellij_sessions_into_panes_and_clients, reconcile_ssh_discovery_inner,
    remote_quota_err_source, resolve_remote_project_arg, resolve_remote_session_roots,
    rewrite_dsh_argv_for_node_bridge, stderr_means_zellij_not_found, validate_stage_filename,
    validate_tmux_pane_id, zellij_suspend_resume_argv, HostCircuitBreaker, HostProbeOutcome,
    NodeProvider, NodeSnapshot, RemoteFileRead, RemoteSessionLookup, RemoteSpawnOutcome,
    RemoteSpawnReq, SshDiscoveryState, SshSpawnedPaneMeta, StagedFileCache, DSH_BRIDGE_SCRIPT,
    REMOTE_FILE_READ_PY, REMOTE_PATH_BOOTSTRAP, REMOTE_SF_STAT_FN, REMOTE_TMUX_AGENT_ENV_SYNC_FN,
};
use crate::remote_mirror::{RemoteFileStat, RemoteTranscriptMirror};
use starfane_proto::{
    id, AgentKind, ApiError, Confidence, DaemonEvent, DeliveryLevel, DeliveryReport,
    DeliveryStatus, ErrorCode, GateCheck, GateReport, HostId, HostKind, HostRecord, HostStatus,
    PaneId, PaneResolution, SessionFileReadResponse, SessionFilesResponse, SessionGitDiffResponse,
    SessionId, SessionRecord, SessionState,
};
use starfane_tmux::{
    adaptive_paste_settle_ms, build_snapshot, capture_zellij_backup_sessions,
    check_injection_gate_with_screen, check_interactive_gate, detect_blocking_startup_prompt,
    is_paste_stuck_in_prompt, is_user_watching, is_zellij_pane_id, qualify_host_pane,
    qualify_host_session, restore_zellij_sessions, shell_single_quote, split_host_prefix,
    ssh_universal_quote, validate_interactive_key, validate_interactive_text, CaptureRequest,
    DiscoverOptions, ExecBytesOutput, ExecOutput, ExecTransport, GateConfig, PaneAgentHint,
    PanePreview, RestoreOptions, RestoreReport, SuspendPaneReq, TerminalMux, Tmux,
    TmuxBackupSnapshot, TmuxError, WakePaneReq, ZellijMux, MAX_FULL_CAPTURE_LINES,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Hard upper bound for staging a local input file over a Bridge node (`4 MiB`).
pub const MAX_BRIDGE_STAGE_BYTES: usize = 4 * 1024 * 1024;
/// Hard upper bound for pulling a remote file over a Bridge node (`4 MiB`).
pub const MAX_BRIDGE_PULL_BYTES: usize = 4 * 1024 * 1024;
/// Raw byte chunk size (`36 KiB` -> `48 KiB` Base64) per `exec_cmd` invocation when staging
/// multi-chunk files without `push_cmd` (stays safely below Linux 128 KiB `MAX_ARG_STRLEN`).
const BRIDGE_B64_CHUNK_RAW_BYTES: usize = 36 * 1024;
/// Max bytes mirrored per transcript sync pass over a Bridge node (`512 KiB`).
const BRIDGE_TRANSCRIPT_DELTA_MAX_BYTES: u64 = 512 * 1024;
/// Upper bound on captured stdout/stderr per bridge subprocess (`16 MiB`).
const MAX_BRIDGE_PROCESS_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_BRIDGE_PROCESS_STDERR_BYTES: usize = 256 * 1024;
const RTT_UNSET: u64 = u64::MAX;
const BRIDGE_PING_INTERVAL_MS: u64 = 20_000;
const BRIDGE_BG_MAX_CONCURRENT: usize = 3;
const BRIDGE_INTERACTIVE_MAX_CONCURRENT: usize = 1;

static BRIDGE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Portable POSIX shell helper computing lowercase hex SHA-256 and portable Base64 decode on remote.
const REMOTE_BRIDGE_CRYPTO_FN: &str = r#"sf_b64_dec() {
  if [ "$(printf 'b2s=' | base64 -d 2>/dev/null)" = "ok" ]; then
    base64 -d
  elif [ "$(printf 'b2s=' | base64 -D 2>/dev/null)" = "ok" ]; then
    base64 -D
  elif [ "$(printf 'b2s=' | openssl base64 -d -A 2>/dev/null)" = "ok" ]; then
    openssl base64 -d -A
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import base64,sys; sys.stdout.buffer.write(base64.b64decode(sys.stdin.buffer.read()))'
  else
    return 127
  fi
}
sf_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" 2>/dev/null | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" 2>/dev/null | awk '{print tolower($1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$1" 2>/dev/null | awk '{print tolower($NF)}'
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1" 2>/dev/null
  else
    printf 'none\n'
  fi
}
"#;

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 & Base64 Decoder (Zero External Crates)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Compute lowercase 64-char hex FIPS 180-4 SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let compress = |st: &mut [u32; 8], block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *word = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *st;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        st[0] = st[0].wrapping_add(a);
        st[1] = st[1].wrapping_add(b);
        st[2] = st[2].wrapping_add(c);
        st[3] = st[3].wrapping_add(d);
        st[4] = st[4].wrapping_add(e);
        st[5] = st[5].wrapping_add(f);
        st[6] = st[6].wrapping_add(g);
        st[7] = st[7].wrapping_add(h);
    };

    let mut chunks = data.chunks_exact(64);
    for chunk in &mut chunks {
        let mut block = [0u8; 64];
        block.copy_from_slice(chunk);
        compress(&mut state, &block);
    }

    let rem = chunks.remainder();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_tail_len = if rem.len() < 56 { 64 } else { 128 };
    tail[total_tail_len - 8..total_tail_len].copy_from_slice(&bit_len.to_be_bytes());

    for block_slice in tail[..total_tail_len].chunks_exact(64) {
        let mut block = [0u8; 64];
        block.copy_from_slice(block_slice);
        compress(&mut state, &block);
    }

    let mut out = String::with_capacity(64);
    for word in state {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

pub fn decode_base64(raw: &str) -> Result<Vec<u8>, String> {
    let mut clean: Vec<u8> = Vec::with_capacity(raw.len());
    for b in raw.bytes() {
        if !b.is_ascii_whitespace() {
            clean.push(b);
        }
    }
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    if clean.len() % 4 != 0 {
        return Err(format!(
            "invalid base64 length {} (not a multiple of 4)",
            clean.len()
        ));
    }
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte 0x{b:02x}")),
        }
    };
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let total_quads = clean.len() / 4;
    for (idx, quad) in clean.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == total_quads;
        let pad = if quad[3] == b'=' {
            if !is_last {
                return Err("unexpected '=' padding before final base64 block".into());
            }
            if quad[2] == b'=' {
                2
            } else {
                1
            }
        } else if quad[0] == b'=' || quad[1] == b'=' || quad[2] == b'=' {
            return Err("misplaced '=' padding in base64 block".into());
        } else {
            0
        };
        let v0 = u32::from(val(quad[0])?);
        let v1 = u32::from(val(quad[1])?);
        let v2 = if pad == 2 {
            0
        } else {
            u32::from(val(quad[2])?)
        };
        let v3 = if pad >= 1 {
            0
        } else {
            u32::from(val(quad[3])?)
        };
        let triple = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((triple >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// BridgeExec (`starfane_tmux::ExecTransport` implementation)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct BridgeExec {
    provider: String,
    exec_cmd: Vec<String>,
    timeout: Duration,
    rtt_ewma_ms: Arc<AtomicU64>,
}

impl fmt::Debug for BridgeExec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeExec")
            .field("provider", &self.provider)
            .field("exec_cmd_bin", &self.exec_cmd.first())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl BridgeExec {
    pub fn new(provider: &str, exec_cmd: Vec<String>, connect_timeout_secs: u64) -> Self {
        let secs = connect_timeout_secs.max(8);
        Self {
            provider: provider.to_string(),
            exec_cmd,
            timeout: Duration::from_secs(secs),
            rtt_ewma_ms: Arc::new(AtomicU64::new(RTT_UNSET)),
        }
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn endpoint_label(&self) -> String {
        format!("bridge:{}", self.provider)
    }

    pub fn rtt_ms(&self) -> Option<u64> {
        let v = self.rtt_ewma_ms.load(Ordering::Acquire);
        (v != RTT_UNSET).then_some(v)
    }

    pub fn record_rtt_sample(&self, sample_ms: u64) {
        let sample = sample_ms.min(RTT_UNSET - 1);
        let mut prev = self.rtt_ewma_ms.load(Ordering::Acquire);
        loop {
            let next = if prev == RTT_UNSET {
                sample
            } else {
                prev.saturating_mul(3)
                    .saturating_add(sample)
                    .saturating_add(2)
                    / 4
            };
            match self.rtt_ewma_ms.compare_exchange_weak(
                prev,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
    }

    /// Build `(program, args)` from `exec_cmd` by substituting `{cmd}` in args or appending as
    /// trailing arg — never invoking a local Hub shell.
    pub fn build_exec_argv(
        &self,
        remote_shell_cmd: &str,
    ) -> Result<(PathBuf, Vec<String>), TmuxError> {
        let Some(first) = self
            .exec_cmd
            .first()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            return Err(TmuxError::InvalidRequest(
                "bridge exec_cmd cannot be empty".into(),
            ));
        };
        let bin = PathBuf::from(first);
        let mut args = Vec::with_capacity(self.exec_cmd.len());
        let mut replaced = false;
        for tpl in &self.exec_cmd[1..] {
            if tpl.contains("{cmd}") {
                args.push(tpl.replace("{cmd}", remote_shell_cmd));
                replaced = true;
            } else {
                args.push(tpl.clone());
            }
        }
        if !replaced {
            args.push(remote_shell_cmd.to_string());
        }
        Ok((bin, args))
    }

    pub fn probe_rtt(&self) -> Result<u64, TmuxError> {
        let probe_cmd = "/bin/sh -c 'printf pong'";
        let (bin, args) = self.build_exec_argv(probe_cmd)?;
        let started = Instant::now();
        let out = run_local_argv_with_timeout(&bin, &args, None, self.timeout)?;
        let elapsed_ms = started.elapsed().as_millis().min((RTT_UNSET - 1) as u128) as u64;
        if !out.success() {
            return Err(TmuxError::Command {
                args: format!("{} {}", bin.display(), args.join(" ")),
                code: out.exit_code,
                stderr: out.stderr,
            });
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if !text.contains("pong") {
            return Err(TmuxError::Parse(format!(
                "bridge probe unexpected output: {:?}",
                text.trim()
            )));
        }
        self.record_rtt_sample(elapsed_ms);
        Ok(elapsed_ms)
    }
}

impl ExecTransport for BridgeExec {
    fn run(
        &self,
        bin: &Path,
        args: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<ExecOutput, TmuxError> {
        let mut parts = Vec::with_capacity(1 + args.len());
        parts.push(ssh_universal_quote(&bin.to_string_lossy()));
        for a in args {
            parts.push(ssh_universal_quote(a));
        }
        let script = format!("{REMOTE_PATH_BOOTSTRAP}exec {}", parts.join(" "));
        self.run_shell_bytes(&script, stdin, self.timeout)
            .map(ExecBytesOutput::into_utf8_lossy)
    }

    fn run_shell(&self, script: &str) -> Result<ExecOutput, TmuxError> {
        self.run_shell_bytes(script, None, self.timeout)
            .map(ExecBytesOutput::into_utf8_lossy)
    }

    fn run_shell_bytes(
        &self,
        script: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ExecBytesOutput, TmuxError> {
        let remote_cmd = format!("/bin/sh -c {}", ssh_universal_quote(script));
        let (prog, argv) = self.build_exec_argv(&remote_cmd)?;
        run_local_argv_with_timeout(&prog, &argv, stdin, timeout)
    }

    fn is_local(&self) -> bool {
        false
    }
}

fn build_transfer_argv(
    cmd_tpl: &[String],
    src: &str,
    dst: &str,
) -> Result<(PathBuf, Vec<String>), ApiError> {
    let Some(first) = cmd_tpl.first().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Err(ApiError::bad_request("bridge transfer command is empty"));
    };
    let bin = PathBuf::from(first);
    let mut args = Vec::with_capacity(cmd_tpl.len() + 2);
    let mut used_src = false;
    let mut used_dst = false;
    for tpl in &cmd_tpl[1..] {
        let mut rendered = tpl.clone();
        if rendered.contains("{src}") {
            rendered = rendered.replace("{src}", src);
            used_src = true;
        }
        if rendered.contains("{dst}") {
            rendered = rendered.replace("{dst}", dst);
            used_dst = true;
        }
        args.push(rendered);
    }
    if !used_src {
        args.push(src.to_string());
    }
    if !used_dst {
        args.push(dst.to_string());
    }
    Ok((bin, args))
}

fn run_local_argv_with_timeout(
    bin: &Path,
    args: &[String],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<ExecBytesOutput, TmuxError> {
    let shown = format!("{} {}", bin.display(), args.join(" "));
    let mut cmd = Command::new(bin);
    cmd.args(args);
    match starfane_tmux::run_command_polled(
        &mut cmd,
        stdin,
        timeout,
        MAX_BRIDGE_PROCESS_STDOUT_BYTES,
        MAX_BRIDGE_PROCESS_STDERR_BYTES,
    ) {
        Ok(res) => Ok(ExecBytesOutput {
            stdout: res.stdout,
            stderr: String::from_utf8_lossy(&res.stderr).into_owned(),
            exit_code: res.exit_code,
        }),
        Err(starfane_tmux::PolledExecError::Timeout) => Err(TmuxError::Timeout {
            args: shown,
            secs: timeout.as_secs().max(1),
        }),
        Err(starfane_tmux::PolledExecError::Io { what, source }) => Err(TmuxError::Io {
            what: format!("{what} bridge command: {shown}"),
            source,
        }),
    }
}

fn validate_remote_abs_path(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return Err(ApiError::bad_request(
            "remote path must be a non-empty absolute path",
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "remote path contains forbidden control characters",
        ));
    }
    if Path::new(trimmed)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(ApiError::bad_request(
            "remote path cannot contain '..' traversal segments",
        ));
    }
    Ok(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// BridgeNodeProvider (`NodeProvider` implementation)
// ---------------------------------------------------------------------------

pub struct BridgeNodeProvider {
    host_id: HostId,
    bridge_provider: String,
    default_display_name: String,
    last_display_name: Mutex<String>,
    ownership: NotifyOwnership,
    include_shell_panes: bool,
    auto_suspend_idle_mins: Option<u64>,
    auto_restore_on_reboot: bool,
    state_dir: PathBuf,
    transport: Arc<BridgeExec>,
    push_cmd: Vec<String>,
    pull_cmd: Vec<String>,
    tmux: Tmux,
    tmux_bin: String,
    tmux_socket: Option<String>,
    zellij_enabled: bool,
    zellij_bin: String,
    zellij: ZellijMux,
    claude_bin: String,
    codex_bin: String,
    agy_bin: String,
    dsh_bin: String,
    mirror: Arc<RemoteTranscriptMirror>,
    transcript_index: Arc<TranscriptIndexCache>,
    io_sem: Arc<Semaphore>,
    interactive_sem: Arc<Semaphore>,
    circuit: Arc<Mutex<HostCircuitBreaker>>,
    discovery: Arc<Mutex<SshDiscoveryState>>,
    staged_cache: Mutex<StagedFileCache>,
    last_sync_ms: AtomicU64,
    last_ping_ms: AtomicU64,
}

impl BridgeNodeProvider {
    pub fn new(cfg: &NodeConfig, state_dir: &Path) -> Self {
        Self::with_shared_caches(
            cfg,
            state_dir,
            Arc::new(RemoteTranscriptMirror::new(state_dir.to_path_buf())),
            Arc::new(TranscriptIndexCache::default()),
        )
    }

    pub fn with_shared_caches(
        cfg: &NodeConfig,
        state_dir: &Path,
        mirror: Arc<RemoteTranscriptMirror>,
        transcript_index: Arc<TranscriptIndexCache>,
    ) -> Self {
        let host_id = HostId::new(cfg.id.trim());
        let bridge_provider = cfg
            .normalized_bridge_provider()
            .unwrap_or("custom")
            .to_string();
        let display = cfg
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(host_id.as_str())
            .to_string();
        let transport = Arc::new(BridgeExec::new(
            &bridge_provider,
            cfg.exec_cmd.clone(),
            cfg.effective_connect_timeout_secs(),
        ));
        let tmux_bin = if cfg.tmux_bin.trim().is_empty() {
            "tmux".to_string()
        } else {
            cfg.tmux_bin.trim().to_string()
        };
        let tmux_socket = {
            let s = cfg.tmux_socket.trim();
            (!s.is_empty()).then(|| s.to_string())
        };
        let tmux = Tmux::with_transport(
            PathBuf::from(&tmux_bin),
            tmux_socket.clone(),
            transport.clone(),
        );
        let zellij_bin = if cfg.zellij_bin.trim().is_empty() {
            "zellij".to_string()
        } else {
            cfg.zellij_bin.trim().to_string()
        };
        let zellij = ZellijMux::with_transport(PathBuf::from(&zellij_bin), transport.clone());

        Self {
            circuit: Arc::new(Mutex::new(HostCircuitBreaker::new(host_id.as_str()))),
            host_id,
            bridge_provider,
            last_display_name: Mutex::new(display.clone()),
            default_display_name: display,
            ownership: cfg.effective_ownership(),
            include_shell_panes: cfg.include_shell_panes,
            auto_suspend_idle_mins: cfg.auto_suspend_idle_mins.filter(|&m| m > 0),
            auto_restore_on_reboot: cfg.auto_restore_on_reboot,
            state_dir: state_dir.to_path_buf(),
            transport,
            push_cmd: cfg.push_cmd.clone(),
            pull_cmd: cfg.pull_cmd.clone(),
            tmux,
            tmux_bin,
            tmux_socket,
            zellij_enabled: cfg.zellij_enabled,
            zellij_bin,
            zellij,
            claude_bin: cfg.agent_bin(AgentKind::Claude),
            codex_bin: cfg.agent_bin(AgentKind::Codex),
            agy_bin: cfg.agent_bin(AgentKind::Agy),
            dsh_bin: cfg.agent_bin(AgentKind::Dsh),
            mirror,
            transcript_index,
            io_sem: Arc::new(Semaphore::new(BRIDGE_BG_MAX_CONCURRENT)),
            interactive_sem: Arc::new(Semaphore::new(BRIDGE_INTERACTIVE_MAX_CONCURRENT)),
            discovery: Arc::new(Mutex::new(SshDiscoveryState::default())),
            staged_cache: Mutex::new(StagedFileCache::default()),
            last_sync_ms: AtomicU64::new(RTT_UNSET),
            last_ping_ms: AtomicU64::new(0),
        }
    }

    pub fn bridge_provider(&self) -> &str {
        &self.bridge_provider
    }

    pub fn transport(&self) -> &Arc<BridgeExec> {
        &self.transport
    }

    /// Evaluate the full `starfane-tmux` 7-point automated injection gate against a live Bridge pane.
    pub async fn verify_seven_point_gate(
        &self,
        local_pane: &PaneId,
        session_state: SessionState,
        cfg: &GateConfig,
    ) -> Result<GateReport, ApiError> {
        validate_tmux_pane_id(local_pane)?;
        let _permit = self
            .interactive_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
        let agent = self
            .discovery
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pane_agent
            .get(local_pane)
            .copied()
            .unwrap_or(AgentKind::Claude);
        let tmux = self.tmux.clone();
        let pane = local_pane.clone();
        let gate_cfg = cfg.clone();
        tokio::task::spawn_blocking(move || {
            let panes = tmux.list_panes()?;
            let Some(pane_info) = panes.into_iter().find(|p| p.pane_id == pane) else {
                return Ok(GateReport::from_checks(
                    vec![(GateCheck::PaneAlive, false)],
                    Some(format!("pane {pane} not found")),
                ));
            };
            let clients = tmux.list_clients().unwrap_or_default();
            let cursor_line = tmux
                .cursor_line(&pane, pane_info.cursor_y)
                .unwrap_or_default();
            let screen = tmux.capture_visible_screen(&pane).ok();
            let now_s = id::now_ms() / 1_000;
            Ok(check_injection_gate_with_screen(
                &pane_info,
                &clients,
                session_state,
                agent,
                &cursor_line,
                screen.as_deref(),
                &gate_cfg,
                now_s,
            ))
        })
        .await
        .map_err(|e| ApiError::internal(format!("bridge gate join: {e}")))?
        .map_err(|e: TmuxError| ApiError::new(ErrorCode::Unavailable, format!("bridge gate: {e}")))
    }

    fn tmux_cmd_prefix(&self) -> String {
        match &self.tmux_socket {
            Some(s) => format!(
                "{} -L {}",
                shell_single_quote(&self.tmux_bin),
                shell_single_quote(s)
            ),
            None => shell_single_quote(&self.tmux_bin),
        }
    }

    fn agent_bin(&self, agent: AgentKind) -> &str {
        match agent {
            AgentKind::Claude => &self.claude_bin,
            AgentKind::Codex => &self.codex_bin,
            AgentKind::Agy => &self.agy_bin,
            AgentKind::Dsh => &self.dsh_bin,
            AgentKind::Shell => "sh",
        }
    }

    fn extra_agent_bin_names(&self) -> String {
        let mut names = Vec::new();
        for raw in [
            &self.claude_bin,
            &self.codex_bin,
            &self.agy_bin,
            &self.dsh_bin,
        ] {
            let base = Path::new(raw)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(raw)
                .trim()
                .to_ascii_lowercase();
            if !base.is_empty()
                && !matches!(base.as_str(), "claude" | "codex" | "agy" | "dsh" | "sh")
                && base
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                && !names.contains(&base)
            {
                names.push(base);
            }
        }
        names.join(" ")
    }

    async fn stage_remote_dsh_bridge_chunked(&self, bridge_abs: &str) -> Result<(), ApiError> {
        let bytes = DSH_BRIDGE_SCRIPT.as_bytes();
        let seq = BRIDGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_abs = format!("{bridge_abs}.tmp.{seq}");
        let dst_q = shell_single_quote(bridge_abs);
        let tmp_q = shell_single_quote(&tmp_abs);
        let chunks: Vec<&[u8]> = bytes.chunks(BRIDGE_B64_CHUNK_RAW_BYTES).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let b64 = encode_base64(chunk);
            let op = if idx == 0 { ">" } else { ">>" };
            let finalize = if idx + 1 == chunks.len() {
                format!("\nchmod 755 {tmp_q} && mv -f {tmp_q} {dst_q}")
            } else {
                String::new()
            };
            let script = format!(
                "{crypto}\nDST={dst_q}\nTMP={tmp_q}\nmkdir -p \"$(dirname \"$DST\")\" || exit 2\n(printf '%s' '{b64}' | sf_b64_dec {op} \"$TMP\") || {{ rm -f \"$TMP\"; exit 3; }}{finalize}\n",
                crypto = REMOTE_BRIDGE_CRYPTO_FN,
            );
            let out = self
                .exec_remote_script(&script, self.transport.timeout())
                .await
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge stage dsh-bridge failed on {}: {e}", self.host_id),
                    )
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge stage dsh-bridge failed on {}: {}",
                        self.host_id,
                        out.stderr.trim()
                    ),
                ));
            }
        }
        Ok(())
    }

    fn ensure_zellij_enabled(&self) -> Result<(), ApiError> {
        if self.zellij_enabled {
            Ok(())
        } else {
            Err(ApiError::bad_request(format!(
                "zellij is disabled on bridge node {}",
                self.host_id
            )))
        }
    }

    fn map_zellij_error(&self, op: &str, err: TmuxError) -> ApiError {
        match err {
            TmuxError::InvalidRequest(m) | TmuxError::InvalidText(m) => ApiError::bad_request(m),
            TmuxError::Command {
                code, ref stderr, ..
            } if code != Some(255) && stderr_means_zellij_not_found(stderr) => ApiError::not_found(
                format!("bridge {} zellij {op}: {}", self.host_id, stderr.trim()),
            ),
            other => ApiError::new(
                ErrorCode::Unavailable,
                format!("bridge {} zellij {op}: {other}", self.host_id),
            ),
        }
    }

    async fn run_zellij_blocking<T, F>(
        &self,
        sem: &Arc<Semaphore>,
        op: &str,
        check_circuit: bool,
        f: F,
    ) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(ZellijMux) -> Result<T, TmuxError> + Send + 'static,
    {
        self.ensure_zellij_enabled()?;
        if check_circuit {
            let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
            cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
        }
        let _permit = sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::internal("bridge semaphore closed"))?;
        let zj = self.zellij.clone();
        let res = tokio::task::spawn_blocking(move || f(zj))
            .await
            .map_err(|e| ApiError::internal(format!("bridge zellij {op} join: {e}")))?;
        match res {
            Ok(val) => {
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();
                Ok(val)
            }
            Err(err) => {
                if is_ssh_transport_tmux_error(&err) {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), err.to_string());
                }
                Err(self.map_zellij_error(op, err))
            }
        }
    }

    async fn exec_remote_script(
        &self,
        script: &str,
        timeout: Duration,
    ) -> Result<ExecBytesOutput, TmuxError> {
        let transport = self.transport.clone();
        let script_owned = script.to_string();
        tokio::task::spawn_blocking(move || transport.run_shell_bytes(&script_owned, None, timeout))
            .await
            .map_err(|e| TmuxError::Io {
                what: "join bridge script".into(),
                source: std::io::Error::other(e.to_string()),
            })?
    }

    async fn maybe_refresh_rtt(&self, force: bool) {
        let now = id::now_ms();
        if !force && self.transport.rtt_ms().is_some() {
            let last = self.last_ping_ms.load(Ordering::Acquire);
            if now.saturating_sub(last) < BRIDGE_PING_INTERVAL_MS {
                return;
            }
        }
        let transport = self.transport.clone();
        if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || transport.probe_rtt()).await {
            self.last_ping_ms.store(id::now_ms(), Ordering::Release);
        }
    }

    /// Fetch a remote file (`<= max_bytes`, capped at `MAX_BRIDGE_PULL_BYTES`) using `pull_cmd` if
    /// configured, or verified Base64-over-`exec_cmd` fallback with exact byte size + SHA-256 check.
    pub async fn fetch_remote_file_verified(
        &self,
        remote_path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ApiError> {
        let clean_path = validate_remote_abs_path(remote_path)?;
        let cap = max_bytes.clamp(1, MAX_BRIDGE_PULL_BYTES);

        {
            let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
            cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
        }
        let _permit = self
            .io_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

        if !self.pull_cmd.is_empty() {
            return self.fetch_via_pull_cmd(&clean_path, cap).await;
        }
        self.fetch_via_base64_exec(&clean_path, cap).await
    }

    async fn fetch_via_pull_cmd(&self, clean_path: &str, cap: usize) -> Result<Vec<u8>, ApiError> {
        let pq = shell_single_quote(clean_path);
        let meta_script = format!(
            r#"{bootstrap}{crypto}
P={pq}
if [ ! -e "$P" ]; then printf 'ERR:NOT_FOUND\n'; exit 0; fi
if [ ! -f "$P" ]; then printf 'ERR:NOT_FILE\n'; exit 0; fi
SZ=$(wc -c < "$P" | tr -d ' \t\r\n')
if [ "$SZ" -gt {cap} ]; then printf 'ERR:TOO_LARGE:%s\n' "$SZ"; exit 0; fi
SHA=$(sf_sha256 "$P")
printf 'META %s %s\n' "$SZ" "$SHA"
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            crypto = REMOTE_BRIDGE_CRYPTO_FN,
            pq = pq,
            cap = cap,
        );
        let meta_out = self
            .exec_remote_script(&meta_script, self.transport.timeout())
            .await
            .map_err(|e| {
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), e.to_string());
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("bridge pull preflight: {e}"),
                )
            })?
            .into_utf8_lossy();
        if !meta_out.success {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("bridge pull preflight failed: {}", meta_out.stderr.trim()),
            ));
        }
        let first = meta_out.stdout.lines().next().unwrap_or("").trim();
        if first == "ERR:NOT_FOUND" {
            return Err(ApiError::not_found(format!(
                "remote file not found: {clean_path}"
            )));
        }
        if first == "ERR:NOT_FILE" {
            return Err(ApiError::bad_request(format!(
                "remote path is not a regular file: {clean_path}"
            )));
        }
        if let Some(sz) = first.strip_prefix("ERR:TOO_LARGE:") {
            return Err(ApiError::bad_request(format!(
                "remote file {clean_path} size ({sz} bytes) exceeds limit ({cap} bytes)"
            )));
        }
        let Some(rest) = first.strip_prefix("META ") else {
            return Err(ApiError::internal(format!(
                "unexpected bridge pull preflight output: {first:?}"
            )));
        };
        let mut parts = rest.split_whitespace();
        let expected_sz: usize = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| ApiError::internal("invalid bridge pull size"))?;
        let expected_sha = parts.next().unwrap_or("none").to_string();

        let tmp_dir = self.state_dir.join("bridge-tmp");
        let seq = BRIDGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let local_tmp = tmp_dir.join(format!("pull-{}-{seq}.tmp", std::process::id()));
        let (bin, args) =
            build_transfer_argv(&self.pull_cmd, clean_path, &local_tmp.to_string_lossy())?;
        let timeout = self.transport.timeout().max(Duration::from_secs(20));
        let local_tmp_clone = local_tmp.clone();

        let res = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ApiError> {
            fs::create_dir_all(&tmp_dir).map_err(|e| {
                ApiError::internal(format!("create bridge-tmp {}: {e}", tmp_dir.display()))
            })?;
            let out = run_local_argv_with_timeout(&bin, &args, None, timeout).map_err(|e| {
                let _ = fs::remove_file(&local_tmp_clone);
                ApiError::new(ErrorCode::Unavailable, format!("bridge pull_cmd: {e}"))
            })?;
            if !out.success() {
                let _ = fs::remove_file(&local_tmp_clone);
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge pull_cmd exited {:?}: {}",
                        out.exit_code,
                        out.stderr.trim()
                    ),
                ));
            }
            let data = fs::read(&local_tmp_clone).map_err(|e| {
                let _ = fs::remove_file(&local_tmp_clone);
                ApiError::internal(format!("read pulled file: {e}"))
            });
            let _ = fs::remove_file(&local_tmp_clone);
            data
        })
        .await
        .map_err(|e| ApiError::internal(format!("bridge pull join: {e}")))??;

        if res.len() != expected_sz {
            return Err(ApiError::internal(format!(
                "bridge pull size mismatch: expected {expected_sz} bytes, got {}",
                res.len()
            )));
        }
        if expected_sha != "none" && expected_sha.len() == 64 {
            let actual_sha = sha256_hex(&res);
            if actual_sha != expected_sha {
                return Err(ApiError::internal(format!(
                    "bridge pull SHA-256 mismatch: expected {expected_sha}, got {actual_sha}"
                )));
            }
        }
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_success();
        Ok(res)
    }

    async fn fetch_via_base64_exec(
        &self,
        clean_path: &str,
        cap: usize,
    ) -> Result<Vec<u8>, ApiError> {
        let pq = shell_single_quote(clean_path);
        let script = format!(
            r#"{bootstrap}{crypto}
P={pq}
if [ ! -e "$P" ]; then printf 'ERR:NOT_FOUND\n'; exit 0; fi
if [ ! -f "$P" ]; then printf 'ERR:NOT_FILE\n'; exit 0; fi
SZ=$(wc -c < "$P" | tr -d ' \t\r\n')
if [ "$SZ" -gt {cap} ]; then printf 'ERR:TOO_LARGE:%s\n' "$SZ"; exit 0; fi
SHA=$(sf_sha256 "$P")
printf '__SF_PULL_META__ %s %s\n' "$SZ" "$SHA"
if [ "$SZ" -gt 0 ]; then
  base64 < "$P" 2>/dev/null || openssl base64 -e < "$P"
fi
printf '\n__SF_PULL_END__\n'
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            crypto = REMOTE_BRIDGE_CRYPTO_FN,
            pq = pq,
            cap = cap,
        );
        let timeout = self.transport.timeout().max(Duration::from_secs(20));
        let out = self
            .exec_remote_script(&script, timeout)
            .await
            .map_err(|e| {
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), e.to_string());
                ApiError::new(ErrorCode::Unavailable, format!("bridge base64 pull: {e}"))
            })?
            .into_utf8_lossy();
        if !out.success {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!(
                    "bridge {} base64 pull failed (exit {:?}): {}",
                    self.host_id,
                    out.code,
                    out.stderr.trim()
                ),
            ));
        }

        let clean = out.stdout.replace("\r\n", "\n");
        let first = clean.lines().next().unwrap_or("").trim();
        if first == "ERR:NOT_FOUND" {
            return Err(ApiError::not_found(format!(
                "remote file not found: {clean_path}"
            )));
        }
        if first == "ERR:NOT_FILE" {
            return Err(ApiError::bad_request(format!(
                "remote path is not a regular file: {clean_path}"
            )));
        }
        if let Some(sz) = first.strip_prefix("ERR:TOO_LARGE:") {
            return Err(ApiError::bad_request(format!(
                "remote file {clean_path} size ({sz} bytes) exceeds limit ({cap} bytes)"
            )));
        }

        let Some(meta_idx) = clean.find("__SF_PULL_META__ ") else {
            return Err(ApiError::internal("bridge pull missing __SF_PULL_META__"));
        };
        let after_meta = &clean[meta_idx + "__SF_PULL_META__ ".len()..];
        let Some((meta_line, body_rest)) = after_meta.split_once('\n') else {
            return Err(ApiError::internal("bridge pull truncated header"));
        };
        let mut mp = meta_line.split_whitespace();
        let expected_sz: usize = mp
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| ApiError::internal("bridge pull invalid byte length"))?;
        let expected_sha = mp.next().unwrap_or("none");
        if expected_sz > cap {
            return Err(ApiError::bad_request(format!(
                "remote file size {expected_sz} exceeds cap {cap}"
            )));
        }
        let Some(end_idx) = body_rest.find("__SF_PULL_END__") else {
            return Err(ApiError::internal("bridge pull missing __SF_PULL_END__"));
        };
        let b64_slice = &body_rest[..end_idx];
        let decoded = if expected_sz == 0 {
            Vec::new()
        } else {
            decode_base64(b64_slice)
                .map_err(|e| ApiError::internal(format!("bridge pull invalid base64: {e}")))?
        };
        if decoded.len() != expected_sz {
            return Err(ApiError::internal(format!(
                "bridge pull size mismatch: expected {expected_sz}, decoded {}",
                decoded.len()
            )));
        }
        if expected_sha != "none" && expected_sha.len() == 64 {
            let actual_sha = sha256_hex(&decoded);
            if actual_sha != expected_sha {
                return Err(ApiError::internal(format!(
                    "bridge pull SHA-256 mismatch: expected {expected_sha}, got {actual_sha}"
                )));
            }
        }
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_success();
        Ok(decoded)
    }

    async fn stage_single_file(&self, safe_name: &str, bytes: &[u8]) -> Result<String, ApiError> {
        let expected_len = bytes.len();
        let expected_sha = sha256_hex(bytes);
        let timeout = self.transport.timeout().max(Duration::from_secs(20));

        if !self.push_cmd.is_empty() {
            return self
                .stage_via_push_cmd(safe_name, bytes, expected_len, &expected_sha, timeout)
                .await;
        }

        if bytes.len() <= BRIDGE_B64_CHUNK_RAW_BYTES {
            let b64 = encode_base64(bytes);
            let script = format!(
                r#"{bootstrap}{crypto}
umask 077
DIR="$HOME/.cache/starfane/inputs"
mkdir -p "$DIR" || exit 10
chmod 700 "$DIR" 2>/dev/null || true
TMP="$DIR/{name}.tmp.$$"
DST="$DIR/{name}"
if ! sf_b64_dec > "$TMP" <<'__SF_STAGE_B64__'
{b64}
__SF_STAGE_B64__
then
  rm -f "$TMP" 2>/dev/null || true
  exit 11
fi
SZ=$(wc -c < "$TMP" | tr -d ' \t\r\n')
if [ "$SZ" != "{expected_len}" ]; then
  rm -f "$TMP" 2>/dev/null || true
  printf 'ERR:SIZE:%s\n' "$SZ" >&2
  exit 12
fi
SHA=$(sf_sha256 "$TMP")
if [ "$SHA" != "none" ] && [ "$SHA" != "{expected_sha}" ]; then
  rm -f "$TMP" 2>/dev/null || true
  printf 'ERR:SHA:%s\n' "$SHA" >&2
  exit 13
fi
chmod 600 "$TMP" 2>/dev/null || true
mv -f "$TMP" "$DST" || {{ rm -f "$TMP" 2>/dev/null || true; exit 14; }}
printf 'STAGED:%s\n' "$DST"
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                crypto = REMOTE_BRIDGE_CRYPTO_FN,
                name = safe_name,
                b64 = b64,
                expected_len = expected_len,
                expected_sha = expected_sha,
            );
            let out = self
                .exec_remote_script(&script, timeout)
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("bridge stage file: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge {} stage file failed (exit {:?}): {}",
                        self.host_id,
                        out.code,
                        out.stderr.trim()
                    ),
                ));
            }
            return extract_staged_path(&out.stdout);
        }

        // Multi-chunk Base64 staging for files > 36 KiB up to 4 MiB.
        let nonce = format!(
            "{}.{}",
            std::process::id(),
            BRIDGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let init_script = format!(
            r#"{bootstrap}
umask 077
DIR="$HOME/.cache/starfane/inputs"
mkdir -p "$DIR" || exit 10
chmod 700 "$DIR" 2>/dev/null || true
TMP="$DIR/{name}.part.{nonce}"
: > "$TMP" || exit 11
chmod 600 "$TMP" 2>/dev/null || true
printf 'TMP:%s\n' "$TMP"
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            name = safe_name,
            nonce = nonce,
        );
        let init_out = self
            .exec_remote_script(&init_script, timeout)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge stage init: {e}")))?
            .into_utf8_lossy();
        if !init_out.success {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("bridge stage init failed: {}", init_out.stderr.trim()),
            ));
        }

        for chunk in bytes.chunks(BRIDGE_B64_CHUNK_RAW_BYTES) {
            let chunk_b64 = encode_base64(chunk);
            let append_script = format!(
                r#"{bootstrap}{crypto}
TMP="$HOME/.cache/starfane/inputs/{name}.part.{nonce}"
if [ ! -f "$TMP" ]; then exit 20; fi
if ! sf_b64_dec >> "$TMP" <<'__SF_CHUNK_B64__'
{chunk_b64}
__SF_CHUNK_B64__
then
  rm -f "$TMP" 2>/dev/null || true
  exit 21
fi
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                crypto = REMOTE_BRIDGE_CRYPTO_FN,
                name = safe_name,
                nonce = nonce,
                chunk_b64 = chunk_b64,
            );
            let append_out = self
                .exec_remote_script(&append_script, timeout)
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("bridge stage chunk: {e}"))
                })?;
            if !append_out.success() {
                let cleanup = format!(
                    "rm -f \"$HOME/.cache/starfane/inputs/{safe_name}.part.{nonce}\" 2>/dev/null || true"
                );
                let _ = self
                    .exec_remote_script(&cleanup, Duration::from_secs(5))
                    .await;
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("bridge stage chunk failed: {}", append_out.stderr.trim()),
                ));
            }
        }

        let fin_script = format!(
            r#"{bootstrap}{crypto}
DIR="$HOME/.cache/starfane/inputs"
TMP="$DIR/{name}.part.{nonce}"
DST="$DIR/{name}"
SZ=$(wc -c < "$TMP" | tr -d ' \t\r\n')
if [ "$SZ" != "{expected_len}" ]; then
  rm -f "$TMP" 2>/dev/null || true
  printf 'ERR:SIZE:%s\n' "$SZ" >&2
  exit 12
fi
SHA=$(sf_sha256 "$TMP")
if [ "$SHA" != "none" ] && [ "$SHA" != "{expected_sha}" ]; then
  rm -f "$TMP" 2>/dev/null || true
  printf 'ERR:SHA:%s\n' "$SHA" >&2
  exit 13
fi
chmod 600 "$TMP" 2>/dev/null || true
mv -f "$TMP" "$DST" || {{ rm -f "$TMP" 2>/dev/null || true; exit 14; }}
printf 'STAGED:%s\n' "$DST"
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            crypto = REMOTE_BRIDGE_CRYPTO_FN,
            name = safe_name,
            nonce = nonce,
            expected_len = expected_len,
            expected_sha = expected_sha,
        );
        let fin_out = self
            .exec_remote_script(&fin_script, timeout)
            .await
            .map_err(|e| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!("bridge stage finalize: {e}"),
                )
            })?
            .into_utf8_lossy();
        if !fin_out.success {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("bridge stage finalize failed: {}", fin_out.stderr.trim()),
            ));
        }
        extract_staged_path(&fin_out.stdout)
    }

    async fn stage_via_push_cmd(
        &self,
        safe_name: &str,
        bytes: &[u8],
        expected_len: usize,
        expected_sha: &str,
        timeout: Duration,
    ) -> Result<String, ApiError> {
        let nonce = format!(
            "{}.{}",
            std::process::id(),
            BRIDGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let prep_script = format!(
            r#"{bootstrap}
umask 077
DIR="$HOME/.cache/starfane/inputs"
mkdir -p "$DIR" || exit 10
chmod 700 "$DIR" 2>/dev/null || true
printf 'REMOTE_TMP:%s/%s.push.%s\n' "$DIR" "{safe_name}" "{nonce}"
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
        );
        let prep_out = self
            .exec_remote_script(&prep_script, timeout)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge push prep: {e}")))?
            .into_utf8_lossy();
        if !prep_out.success {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("bridge push prep failed: {}", prep_out.stderr.trim()),
            ));
        }
        let remote_tmp = prep_out
            .stdout
            .lines()
            .find_map(|l| l.strip_prefix("REMOTE_TMP:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::internal("bridge push prep missing REMOTE_TMP"))?
            .to_string();

        let tmp_dir = self.state_dir.join("bridge-tmp");
        let local_src = tmp_dir.join(format!("push-{nonce}-{safe_name}"));
        let (bin, args) =
            build_transfer_argv(&self.push_cmd, &local_src.to_string_lossy(), &remote_tmp)?;
        let payload = bytes.to_vec();
        let local_src_clone = local_src.clone();

        tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
            fs::create_dir_all(&tmp_dir)
                .map_err(|e| ApiError::internal(format!("create bridge-tmp: {e}")))?;
            {
                let mut f = OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&local_src_clone)
                    .map_err(|e| ApiError::internal(format!("write temp push src: {e}")))?;
                f.write_all(&payload)
                    .map_err(|e| ApiError::internal(format!("write temp push src: {e}")))?;
            }
            let out = run_local_argv_with_timeout(&bin, &args, None, timeout);
            let _ = fs::remove_file(&local_src_clone);
            let out = out.map_err(|e| {
                ApiError::new(ErrorCode::Unavailable, format!("bridge push_cmd: {e}"))
            })?;
            if !out.success() {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge push_cmd exited {:?}: {}",
                        out.exit_code,
                        out.stderr.trim()
                    ),
                ));
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("bridge push join: {e}")))??;

        let remote_tmp_q = shell_single_quote(&remote_tmp);
        let verify_script = format!(
            r#"{bootstrap}{crypto}
TMP={remote_tmp_q}
DST="$HOME/.cache/starfane/inputs/{safe_name}"
if [ ! -f "$TMP" ]; then exit 11; fi
SZ=$(wc -c < "$TMP" | tr -d ' \t\r\n')
if [ "$SZ" != "{expected_len}" ]; then
  rm -f "$TMP" 2>/dev/null || true
  printf 'ERR:SIZE:%s\n' "$SZ" >&2
  exit 12
fi
SHA=$(sf_sha256 "$TMP")
if [ "$SHA" != "none" ] && [ "$SHA" != "{expected_sha}" ]; then
  rm -f "$TMP" 2>/dev/null || true
  printf 'ERR:SHA:%s\n' "$SHA" >&2
  exit 13
fi
chmod 600 "$TMP" 2>/dev/null || true
mv -f "$TMP" "$DST" || {{ rm -f "$TMP" 2>/dev/null || true; exit 14; }}
printf 'STAGED:%s\n' "$DST"
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            crypto = REMOTE_BRIDGE_CRYPTO_FN,
        );
        let ver_out = self
            .exec_remote_script(&verify_script, timeout)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge push verify: {e}")))?
            .into_utf8_lossy();
        if !ver_out.success {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("bridge push verification failed: {}", ver_out.stderr.trim()),
            ));
        }
        extract_staged_path(&ver_out.stdout)
    }

    /// Sync a validated remote transcript JSONL tail/delta into the Hub's `remote-cache` directory
    /// over Base64 (`<= 512 KiB` window) with SHA-256 verification.
    async fn sync_transcript_to_local_cache(
        &self,
        remote_home: &str,
        agent: AgentKind,
        remote_path: &str,
    ) -> Result<PathBuf, TmuxError> {
        RemoteTranscriptMirror::validate_remote_transcript_path(remote_home, remote_path)
            .map_err(TmuxError::InvalidRequest)?;
        let local_path = self
            .mirror
            .local_mirror_path(self.host_id.as_str(), agent, remote_path);
        let pq = shell_single_quote(remote_path);
        let max_win = BRIDGE_TRANSCRIPT_DELTA_MAX_BYTES;
        let script = format!(
            r#"{bootstrap}{crypto}
P={pq}
if [ ! -f "$P" ] || [ -L "$P" ]; then printf 'ABSENT\n'; exit 0; fi
SZ=$(wc -c < "$P" | tr -d ' \t\r\n')
TMP=$(mktemp "${{TMPDIR:-/tmp}}/sf-tr.XXXXXX") || exit 10
if [ "$SZ" -le {max_win} ]; then
  cat "$P" > "$TMP"
else
  tail -c {max_win} "$P" | sed '1d' > "$TMP"
fi
CSZ=$(wc -c < "$TMP" | tr -d ' \t\r\n')
SHA=$(sf_sha256 "$TMP")
printf '__SF_TR_META__ %s %s\n' "$CSZ" "$SHA"
if [ "$CSZ" -gt 0 ]; then
  base64 < "$TMP" 2>/dev/null || openssl base64 -e < "$TMP"
fi
rm -f "$TMP" 2>/dev/null || true
printf '\n__SF_TR_END__\n'
"#,
            bootstrap = REMOTE_PATH_BOOTSTRAP,
            crypto = REMOTE_BRIDGE_CRYPTO_FN,
        );
        let out = self
            .exec_remote_script(
                &script,
                self.transport.timeout().max(Duration::from_secs(15)),
            )
            .await?
            .into_utf8_lossy();
        if !out.success {
            return Err(TmuxError::Command {
                args: "bridge sync transcript".into(),
                code: out.code,
                stderr: out.stderr,
            });
        }
        let clean = out.stdout.replace("\r\n", "\n");
        if clean.lines().next().unwrap_or("").trim() == "ABSENT" {
            return Ok(local_path);
        }
        let Some(meta_idx) = clean.find("__SF_TR_META__ ") else {
            return Err(TmuxError::Parse("missing __SF_TR_META__".into()));
        };
        let after = &clean[meta_idx + "__SF_TR_META__ ".len()..];
        let Some((hdr, rest)) = after.split_once('\n') else {
            return Err(TmuxError::Parse("truncated __SF_TR_META__".into()));
        };
        let mut hp = hdr.split_whitespace();
        let expected_sz: usize = hp
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| TmuxError::Parse("invalid transcript byte size".into()))?;
        let expected_sha = hp.next().unwrap_or("none");
        let Some(end_idx) = rest.find("__SF_TR_END__") else {
            return Err(TmuxError::Parse("missing __SF_TR_END__".into()));
        };
        let bytes = if expected_sz == 0 {
            Vec::new()
        } else {
            decode_base64(&rest[..end_idx]).map_err(TmuxError::Parse)?
        };
        if bytes.len() != expected_sz {
            return Err(TmuxError::Parse(format!(
                "transcript size mismatch: expected {expected_sz}, got {}",
                bytes.len()
            )));
        }
        if expected_sha != "none" && expected_sha.len() == 64 && sha256_hex(&bytes) != expected_sha
        {
            return Err(TmuxError::Parse("transcript SHA-256 mismatch".into()));
        }
        if let Some(parent) = local_path.parent() {
            fs::create_dir_all(parent).map_err(|source| TmuxError::Io {
                what: format!("create mirror dir {}", parent.display()),
                source,
            })?;
        }
        fs::write(&local_path, &bytes).map_err(|source| TmuxError::Io {
            what: format!("write mirror file {}", local_path.display()),
            source,
        })?;
        Ok(local_path)
    }

    async fn run_sync_inner(
        &self,
        display_name: &str,
        claimed_external_ids: &HashSet<String>,
        bypass_backoff: bool,
    ) -> Result<NodeSnapshot, String> {
        *self
            .last_display_name
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = display_name.to_string();

        let now_before = id::now_ms();
        if !bypass_backoff {
            let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(until) = cb.active_backoff_until(now_before) {
                let rem = until.saturating_sub(now_before).div_ceil(1_000);
                return Err(cb
                    .last_error()
                    .map(|e| format!("{e} (backoff {rem}s)"))
                    .unwrap_or_else(|| format!("bridge {} in backoff ({rem}s)", self.host_id)));
            }
        }

        let _permit = if bypass_backoff {
            self.interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "bridge interactive semaphore closed".to_string())?
        } else {
            self.io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| "bridge io semaphore closed".to_string())?
        };

        if bypass_backoff || self.transport.rtt_ms().is_none() {
            self.maybe_refresh_rtt(true).await;
        }

        let sync_started = Instant::now();
        let (
            tick,
            cached_fps,
            prev_agy_sig,
            prev_cx_sig,
            known_tr_paths,
            resolved_agy_pids,
            force_panes,
            hot_cursors,
        ) = {
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            ds.discover_tick = ds.discover_tick.saturating_add(1);
            let tick = ds.discover_tick;
            (
                tick,
                ds.cached_tail_fingerprints(tick),
                ds.agy_db_sig.clone(),
                ds.codex_db_sig.clone(),
                ds.known_transcript_paths(),
                ds.resolved_agy_pid_births(),
                ds.force_capture_panes(now_before),
                ds.hot_transcript_cursors(&self.host_id, &self.mirror),
            )
        };

        let script = build_compound_discover_script_v3(
            &self.tmux_cmd_prefix(),
            self.include_shell_panes,
            self.zellij_enabled,
            &self.zellij_bin,
            &self.extra_agent_bin_names(),
            &cached_fps,
            prev_agy_sig.as_deref(),
            prev_cx_sig.as_deref(),
            &known_tr_paths,
            &resolved_agy_pids,
            &force_panes,
            &hot_cursors,
        );

        let exec_res = self
            .exec_remote_script(&script, self.transport.timeout())
            .await;
        let now_hub = id::now_ms();
        let out = match exec_res {
            Ok(o) if o.success() => o.into_utf8_lossy(),
            Ok(o) => {
                let msg = format!(
                    "bridge {} ({}) failed (exit {:?}): {}",
                    self.host_id,
                    self.bridge_provider,
                    o.exit_code,
                    o.stderr.trim()
                );
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(now_hub, msg.clone());
                return Err(msg);
            }
            Err(e) => {
                let msg = e.to_string();
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(now_hub, msg.clone());
                return Err(msg);
            }
        };

        let mut parsed = match parse_ssh_compound_v3_output(&out.stdout, now_hub) {
            Ok(p) => p,
            Err(msg) => {
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(now_hub, msg.clone());
                return Err(msg);
            }
        };
        let hot_deltas = std::mem::take(&mut parsed.hot_deltas);

        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_success();

        let zj_discovered = if self.zellij_enabled && !parsed.zellij_sessions.is_empty() {
            let (zj_panes, zj_clients) = parse_zellij_sessions_into_panes_and_clients(
                &parsed.zellij_sessions,
                parsed.remote_now_ms / 1_000,
            );
            parsed.zellij_panes = zj_panes;
            parsed.zellij_clients = zj_clients;
            self.zellij.discover_panes_from(
                &parsed.zellij_panes,
                DiscoverOptions {
                    include_shell_panes: self.include_shell_panes,
                },
            )
        } else {
            parsed.zellij_sessions.clear();
            parsed.zellij_panes.clear();
            parsed.zellij_clients.clear();
            Vec::new()
        };

        let (mut sessions, live_pane_ids, events, need_mirror, remote_home, tail_map) = {
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            let rec = reconcile_ssh_discovery_inner(
                &mut ds,
                &self.host_id,
                display_name,
                parsed,
                zj_discovered,
                self.include_shell_panes,
                claimed_external_ids,
                now_hub,
            );
            let rh = ds.remote_home.clone().unwrap_or_default();
            let tails: HashMap<PaneId, String> = ds
                .tail_cache
                .iter()
                .map(|(p, e)| (p.clone(), e.tail.clone()))
                .collect();
            (
                rec.sessions,
                rec.live_pane_ids,
                rec.events,
                rec.need_mirror,
                rh,
                tails,
            )
        };

        if !need_mirror.is_empty() && !remote_home.is_empty() {
            use futures_util::stream::{self, StreamExt};
            let valid_targets: Vec<_> = need_mirror
                .into_iter()
                .filter(|(_, _, remote_path, _)| {
                    RemoteTranscriptMirror::validate_remote_transcript_path(
                        &remote_home,
                        remote_path,
                    )
                    .is_ok()
                })
                .collect();
            let hot_deltas_ref = &hot_deltas;
            let remote_home_ref = remote_home.as_str();
            let host_id_ref = self.host_id.as_str();
            let synced_results = stream::iter(valid_targets.into_iter().map(
                |(pane, agent, remote_path, stat_opt)| async move {
                    let synced_path = if let (Some(stat), Some(hd)) =
                        (stat_opt, hot_deltas_ref.get(&remote_path))
                    {
                        if hd.stat.ino == stat.ino && hd.stat.size == stat.size {
                            self.mirror
                                .ingest_inline_delta(
                                    host_id_ref,
                                    remote_home_ref,
                                    agent,
                                    &remote_path,
                                    hd.stat,
                                    hd.base_offset,
                                    &hd.bytes,
                                )
                                .ok()
                                .map(|r| r.local_path)
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    let local_path = match synced_path {
                        Some(p) => p,
                        None => match self
                            .sync_transcript_to_local_cache(remote_home_ref, agent, &remote_path)
                            .await
                        {
                            Ok(p) => p,
                            Err(e) => {
                                log::debug!(
                                    "bridge {} transcript sync skipped for {remote_path}: {e}",
                                    host_id_ref
                                );
                                return None;
                            }
                        },
                    };
                    if !local_path.is_file() {
                        return None;
                    }
                    let ti = Arc::clone(&self.transcript_index);
                    let (metrics, model, effort) = tokio::task::spawn_blocking(move || {
                        ti.sync_and_telemetry(agent, &local_path, now_hub)
                    })
                    .await
                    .ok()?;
                    Some((pane, stat_opt, metrics, model, effort))
                },
            ))
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;

            for item in synced_results.into_iter().flatten() {
                let (pane, stat_opt, metrics, model, effort) = item;
                let qualified_pane = qualify_host_pane(&self.host_id, &pane);
                for s in &mut sessions {
                    if s.pane.as_ref() == Some(&qualified_pane) && !s.is_subagent {
                        if metrics.is_some() {
                            s.metrics = metrics.clone();
                        }
                        if s.model.is_none() {
                            s.model = model.clone();
                        }
                        if s.effort.is_none() {
                            s.effort = effort.clone();
                        }
                    }
                }
                let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(res) = ds.resolved_by_pane.get_mut(&pane) {
                    res.last_stat = stat_opt;
                    res.metrics = metrics;
                    if model.is_some() {
                        res.model = model;
                    }
                    if effort.is_some() {
                        res.effort = effort;
                    }
                }
            }
        }

        let mut output_deltas: Vec<DaemonEvent> = Vec::new();
        {
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            for rec in &sessions {
                if rec.is_subagent || rec.state == SessionState::Ended {
                    continue;
                }
                let Some(local_pane) = rec.pane.as_ref().map(|p| {
                    let (_, raw) = split_host_prefix(p.as_str());
                    PaneId::new(raw)
                }) else {
                    continue;
                };
                let Some(tail) = tail_map.get(&local_pane) else {
                    continue;
                };
                let h = hash_tail(tail);
                let prev_h = ds.last_emitted_tail_hash.insert(local_pane, h);
                if tick > 1 && prev_h.is_some_and(|ph| ph != h) {
                    output_deltas.push(DaemonEvent::Output {
                        seq: 0,
                        session_id: rec.session_id.clone(),
                        start_seq: None,
                        total_messages: None,
                        appended_messages: Vec::new(),
                        live_tail: Some(tail.clone()),
                        metrics: rec.metrics.clone(),
                        dirty: false,
                    });
                }
            }
            ds.last_sessions = sessions.clone();
        }

        let elapsed_sync_ms = sync_started
            .elapsed()
            .as_millis()
            .min((RTT_UNSET - 1) as u128) as u64;
        self.last_sync_ms.store(elapsed_sync_ms, Ordering::Release);

        let count = sessions
            .iter()
            .filter(|s| !s.is_subagent && s.state != SessionState::Ended)
            .count();

        Ok(NodeSnapshot {
            host: HostRecord {
                id: self.host_id.clone(),
                display_name: display_name.to_string(),
                kind: HostKind::Ssh,
                status: HostStatus::Online,
                active_endpoint: Some(self.transport.endpoint_label()),
                last_seen_ms: Some(now_hub),
                error: None,
                session_count: count,
                rtt_ms: self.transport.rtt_ms(),
                sync_ms: Some(elapsed_sync_ms),
                next_retry_ms: None,
                retry_paused: false,
                has_ssh_target: false,
                auto_suspend_idle_mins: self.auto_suspend_idle_mins,
                available_agents: Vec::new(),
            },
            sessions,
            live_pane_ids,
            events,
            output_deltas,
            handoff_statuses: BTreeMap::new(),
        })
    }
}

fn extract_staged_path(stdout: &str) -> Result<String, ApiError> {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("STAGED:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ApiError::internal("bridge stage file missing STAGED path"))
}

fn next_window_name(existing: &[String], agent: AgentKind) -> String {
    let base = agent.as_str();
    if !existing.iter().any(|w| w == base) {
        return base.to_string();
    }
    let mut idx = 2u32;
    loop {
        let cand = format!("{base}-{idx}");
        if !existing.iter().any(|w| w == &cand) {
            return cand;
        }
        idx = idx.saturating_add(1);
    }
}

impl NodeProvider for BridgeNodeProvider {
    fn host_id(&self) -> &HostId {
        &self.host_id
    }

    fn kind(&self) -> HostKind {
        HostKind::Ssh
    }

    fn default_display_name(&self) -> &str {
        &self.default_display_name
    }

    fn notify_ownership(&self) -> NotifyOwnership {
        self.ownership
    }

    fn sync_with_claimed<'a>(
        &'a self,
        display_name: &'a str,
        claimed_external_ids: &'a HashSet<String>,
    ) -> BoxFuture<'a, Result<NodeSnapshot, String>> {
        Box::pin(async move {
            self.run_sync_inner(display_name, claimed_external_ids, false)
                .await
        })
    }

    fn list_tmux_sessions(&self) -> BoxFuture<'_, Result<Vec<String>, ApiError>> {
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;
            let tmux = self.tmux.clone();
            let res = tokio::task::spawn_blocking(move || tmux.list_sessions())
                .await
                .map_err(|e| ApiError::internal(format!("bridge list_sessions join: {e}")))?;
            match res {
                Ok(mut sessions) => {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_success();
                    sessions.sort();
                    sessions.dedup();
                    Ok(sessions)
                }
                Err(e) => {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge list_sessions: {e}"),
                    ))
                }
            }
        })
    }

    fn spawn_session<'a>(
        &'a self,
        display_name: &'a str,
        req: &'a RemoteSpawnReq,
    ) -> BoxFuture<'a, Result<RemoteSpawnOutcome, ApiError>> {
        Box::pin(async move {
            if req.agent.is_shell() {
                return Err(ApiError::bad_request(
                    "cannot spawn plain shell via coding-agent launcher",
                ));
            }
            let target_session = {
                let s = req.tmux_session.trim();
                if s.is_empty() {
                    starfane_tmux::DEFAULT_DETACHED_SESSION.to_string()
                } else if s.contains([':', '.']) || s.chars().any(char::is_control) {
                    return Err(ApiError::bad_request(format!(
                        "invalid tmux session name {s:?}"
                    )));
                } else {
                    s.to_string()
                }
            };
            let explicit_win = match req
                .window_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(w) => {
                    if w.chars().any(char::is_control) {
                        return Err(ApiError::bad_request("window name contains control chars"));
                    }
                    Some(w.to_string())
                }
                None => None,
            };
            let raw_cwd =
                resolve_remote_project_arg(req.project_root.as_deref(), &req.known_host_projects)?;
            if raw_cwd.chars().any(char::is_control) {
                return Err(ApiError::bad_request(
                    "working directory contains control chars",
                ));
            }
            if req.create_dir
                && Path::new(&raw_cwd)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                return Err(ApiError::bad_request(
                    "cannot auto-create working directory containing '..' segments",
                ));
            }

            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;

            let tmux_cmd = self.tmux_cmd_prefix();
            let agent_bin_q = shell_single_quote(self.agent_bin(req.agent));
            let raw_cwd_q = shell_single_quote(&raw_cwd);
            let sess_q = shell_single_quote(&target_session);
            let missing_dir_block = if req.create_dir {
                "if [ -e \"$TARGET\" ] && [ ! -d \"$TARGET\" ]; then printf 'ERR:NOT_A_DIR:%s\\n' \"$TARGET\"; exit 0; fi\nif [ ! -d \"$TARGET\" ]; then mkdir -p \"$TARGET\" 2>/dev/null || { printf 'ERR:MKDIR_FAIL:%s\\n' \"$TARGET\"; exit 0; }; fi"
            } else {
                "if [ ! -d \"$TARGET\" ]; then printf 'ERR:BAD_CWD:%s\\n' \"$TARGET\"; exit 0; fi"
            };
            let agent_cfg_cmd = match req.agent {
                AgentKind::Codex => {
                    "[ -f \"$HOME/.codex/config.toml\" ] && head -c 65536 \"$HOME/.codex/config.toml\" 2>/dev/null || true"
                }
                AgentKind::Agy => {
                    "[ -f \"$HOME/.gemini/antigravity-cli/settings.json\" ] && head -c 65536 \"$HOME/.gemini/antigravity-cli/settings.json\" 2>/dev/null || true"
                }
                AgentKind::Claude | AgentKind::Dsh | AgentKind::Shell => "true",
            };
            let pf_script = format!(
                r#"{bootstrap}
RAW_CWD={raw_cwd_q}
DEFAULT_DIR="$HOME/.agent_session"
if [ -z "$RAW_CWD" ] || [ "$RAW_CWD" = "~/.agent_session" ] || [ "$RAW_CWD" = "$DEFAULT_DIR" ]; then
  TARGET="$DEFAULT_DIR"
  mkdir -p "$TARGET" 2>/dev/null || {{ printf 'ERR:BAD_CWD:%s\n' "$TARGET"; exit 0; }}
elif [ "$RAW_CWD" = "~" ]; then
  TARGET="$HOME"
else
  case "$RAW_CWD" in
    "~/"*) TARGET="$HOME/${{RAW_CWD#~/}}" ;;
    *) TARGET="$RAW_CWD" ;;
  esac
fi
{missing_dir_block}
LEX_CWD="$TARGET"
CANON_CWD=$(cd "$TARGET" 2>/dev/null && pwd -P) || {{ printf 'ERR:BAD_CWD:%s\n' "$TARGET"; exit 0; }}
GIT_ROOT=""
_g="$CANON_CWD"
while :; do
  if [ -e "$_g/.git" ]; then GIT_ROOT="$_g"; break; fi
  [ "$_g" = "/" ] || [ -z "$_g" ] && break
  _parent=${{_g%/*}}
  [ -z "$_parent" ] && _parent="/"
  [ "$_parent" = "$_g" ] && break
  _g="$_parent"
done
AGENT_BIN={agent_bin_q}
RESOLVED_BIN=$(command -v "$AGENT_BIN" 2>/dev/null || true)
if [ -z "$RESOLVED_BIN" ]; then printf 'ERR:MISSING_BIN:%s\n' "$AGENT_BIN"; exit 0; fi
printf '__SF_PF_META__\n'
printf 'REMOTE_HOME=%s\n' "$HOME"
printf 'LEX_CWD=%s\n' "$LEX_CWD"
printf 'CANON_CWD=%s\n' "$CANON_CWD"
printf 'GIT_ROOT=%s\n' "$GIT_ROOT"
printf 'RESOLVED_BIN=%s\n' "$RESOLVED_BIN"
printf '\n__SF_PF_WINDOWS__\n'
{tmux_cmd} list-windows -t "="{sess_q} -F '#{{window_name}}' 2>/dev/null || true
printf '\n__SF_PF_TEAM_TOML__\n'
_team_root="$CANON_CWD"
[ -n "$GIT_ROOT" ] && _team_root="$GIT_ROOT"
[ -f "$_team_root/.starfane/team.toml" ] && head -c 65536 "$_team_root/.starfane/team.toml" 2>/dev/null || true
printf '\n__SF_PF_AGENT_CFG__\n'
{agent_cfg_cmd}
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
            );
            let pf_out = self
                .exec_remote_script(&pf_script, self.transport.timeout())
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge spawn preflight: {e}"),
                    )
                })?
                .into_utf8_lossy();
            if !pf_out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge {} spawn preflight failed: {}",
                        self.host_id,
                        pf_out.stderr.trim()
                    ),
                ));
            }
            let pf = parse_spawn_preflight_output(&self.host_id, &pf_out.stdout)?;
            let win_label =
                explicit_win.unwrap_or_else(|| next_window_name(&pf.existing_windows, req.agent));

            let mut extra = pf
                .team_toml
                .as_deref()
                .and_then(|t| TeamConfig::parse(t).ok())
                .and_then(|t| t.spawn_args.get(&req.agent).cloned())
                .unwrap_or_default();
            starfane_adapters::push_dsh_permission_mode_arg(
                req.agent,
                req.permission_mode.as_deref(),
                &mut extra,
            );
            starfane_adapters::push_codex_launch_options_args(
                req.agent,
                req.codex_sandbox.as_deref(),
                req.codex_approval.as_deref(),
                req.codex_web_search,
                &mut extra,
            );
            starfane_adapters::ensure_bypass_permission_arg(req.agent, &mut extra);
            starfane_adapters::ensure_ancestor_trust_args_remote(
                req.agent,
                pf.agent_cfg.as_deref(),
                &pf.lex_cwd,
                &pf.canon_cwd,
                (!pf.remote_home.is_empty()).then_some(pf.remote_home.as_str()),
                &mut extra,
            );
            if req.agent == AgentKind::Codex && !has_codex_mcp_env_vars_arg(&extra) {
                if let Some(ov) = pf
                    .agent_cfg
                    .as_deref()
                    .and_then(starfane_adapters::codex_mcp_env_vars_override_from_toml)
                {
                    extra.push("-c".into());
                    extra.push(ov);
                }
            }
            starfane_adapters::push_codex_service_tier_arg(
                req.agent,
                req.service_tier.as_deref(),
                &mut extra,
            );
            let effective_model = req
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|m| {
                    if req.agent == AgentKind::Agy {
                        starfane_adapters::resolve_agy_model_id(m, req.effort)
                    } else {
                        m.to_string()
                    }
                });
            let effective_orch = (req.agent == AgentKind::Agy
                && effective_model
                    .as_deref()
                    .is_some_and(starfane_adapters::is_fixed_effort_agy_model))
            .then(|| req.agy_orchestrator.clone())
            .flatten();
            starfane_adapters::push_agy_orchestrator_settings_arg(
                req.agent,
                effective_model.as_deref(),
                effective_orch.as_ref(),
                &mut extra,
            )
            .map_err(|e| ApiError::bad_request(format!("spawn settings: {e}")))?;
            let prompt_clean = req
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| sanitize_line(s, 1000));

            let argv = if let Some(p) = prompt_clean {
                starfane_adapters::build_l4_spawn_cmd(&starfane_adapters::SpawnRequest {
                    agent: req.agent,
                    bin: PathBuf::from(&pf.resolved_bin),
                    cwd: PathBuf::from(&pf.lex_cwd),
                    model: effective_model.clone(),
                    effort: req.effort,
                    name: Some(win_label.clone()),
                    prompt: p,
                    extra_args: extra,
                })
                .map_err(|e| ApiError::bad_request(format!("spawn command: {e}")))?
            } else {
                build_remote_bare_interactive_cmd(
                    req.agent,
                    &pf.resolved_bin,
                    &pf.lex_cwd,
                    effective_model.as_deref(),
                    req.effort,
                    Some(&win_label),
                    &extra,
                )
            };

            let initial_effort = if req.agent == AgentKind::Agy
                && effective_model
                    .as_deref()
                    .is_some_and(starfane_adapters::is_fixed_effort_agy_model)
            {
                Some("fixed".to_string())
            } else {
                req.effort
                    .map(|e| e.as_str().to_string())
                    .or_else(|| {
                        (req.agent == AgentKind::Agy)
                            .then(|| {
                                effective_model
                                    .as_deref()
                                    .and_then(crate::core::metrics::extract_agy_effort_from_model)
                            })
                            .flatten()
                    })
                    .or_else(|| {
                        (req.agent == AgentKind::Codex)
                            .then(|| {
                                pf.agent_cfg
                                    .as_deref()
                                    .and_then(parse_codex_default_effort_toml)
                            })
                            .flatten()
                    })
            };

            let win_q = shell_single_quote(&win_label);
            let cwd_q = shell_single_quote(&pf.lex_cwd);
            let argv_q = argv
                .iter()
                .map(|a| shell_single_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            let spawn_script = format!(
                r##"{bootstrap}{env_sync}REMOTE_NOW_S=$(date +%s)
REMOTE_SPAWN_MS=$((REMOTE_NOW_S * 1000))
SF_TAB=$(printf '\t')
FMT="#{{pane_id}}${{SF_TAB}}#{{session_name}}:#{{window_index}}.#{{pane_index}}${{SF_TAB}}#{{session_name}}-#{{window_name}}"
SESS={sess_q}
WIN={win_q}
CWD={cwd_q}
sf_sync_tmux_agent_env "$SESS" {tmux_cmd}
if {tmux_cmd} has-session -t "=$SESS" 2>/dev/null; then
  OUT=$({tmux_cmd} new-window -d -P -F "$FMT" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -t "=$SESS:" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 11; }}
else
  OUT=$({tmux_cmd} new-session -d -x 140 -y 40 -P -F "$FMT" -s "$SESS" -n "$WIN" -c "$CWD" -e "STARFANE_SPAWNED_AT_MS=$REMOTE_SPAWN_MS" -- {argv_q} 2>&1) || {{ printf '%s\n' "$OUT" >&2; exit 12; }}
fi
PANE_ID=$(printf '%s' "$OUT" | cut -d "$SF_TAB" -f 1)
if _rmeta=$({tmux_cmd} display-message -p -t "$PANE_ID" "#{{session_attached}}:#{{window_panes}}:#{{pane_width}}" 2>/dev/null); then
  case "$_rmeta" in
    0:1:*)
      _pw="${{_rmeta##*:}}"
      [ "${{_pw:-0}}" -gt 0 ] && [ "$_pw" -le 80 ] && {tmux_cmd} resize-window -t "$PANE_ID" -x 140 -y 40 2>/dev/null || true
      ;;
  esac
fi
{tmux_cmd} set-option -p -t "$PANE_ID" remain-on-exit failed 2>/dev/null || true
printf 'SPAWN_MS=%s\n' "$REMOTE_SPAWN_MS"
printf 'SPAWN_OUT=%s\n' "$OUT"
"##,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                env_sync = REMOTE_TMUX_AGENT_ENV_SYNC_FN,
            );
            let sp_out = self
                .exec_remote_script(&spawn_script, self.transport.timeout())
                .await
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge spawn: {e}")))?
                .into_utf8_lossy();
            if !sp_out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge {} spawn failed: {}",
                        self.host_id,
                        sp_out.stderr.trim()
                    ),
                ));
            }
            let now_hub = id::now_ms();
            let mut remote_spawn_ms = now_hub;
            let mut spawn_line = None;
            for line in sp_out.stdout.lines() {
                if let Some(v) = line.strip_prefix("SPAWN_MS=") {
                    if let Ok(ms) = v.trim().parse::<u64>() {
                        if ms > 0 {
                            remote_spawn_ms = ms;
                        }
                    }
                } else if let Some(v) = line.strip_prefix("SPAWN_OUT=") {
                    spawn_line = Some(v.trim_end_matches(['\r', '\n']).to_string());
                }
            }
            let raw_out =
                spawn_line.ok_or_else(|| ApiError::internal("bridge spawn missing SPAWN_OUT"))?;
            let cols = starfane_tmux::split_tmux_fields(&raw_out);
            if cols.len() < 3 {
                return Err(ApiError::internal(format!(
                    "unexpected bridge spawn output: {raw_out:?}"
                )));
            }
            let local_pane = PaneId::new(cols[0].trim());
            validate_tmux_pane_id(&local_pane)?;
            let tmux_target = cols[1].trim().to_string();
            let tmux_label = cols[2].trim().to_string();

            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            let effective_tier = (req.agent == AgentKind::Codex)
                .then(|| {
                    req.service_tier
                        .as_deref()
                        .and_then(starfane_adapters::normalize_codex_service_tier)
                        .map(str::to_string)
                })
                .flatten();
            {
                let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                if !pf.remote_home.is_empty() {
                    ds.remote_home = Some(pf.remote_home);
                }
                ds.recently_closed_panes.remove(&local_pane);
                ds.pane_first_seen_remote_ms
                    .insert(local_pane.clone(), remote_spawn_ms);
                ds.pane_birth_remote_ms
                    .insert(local_pane.clone(), remote_spawn_ms);
                ds.pane_agent.insert(local_pane.clone(), req.agent);
                ds.spawned_panes.insert(
                    local_pane.clone(),
                    SshSpawnedPaneMeta {
                        remote_spawned_at_ms: remote_spawn_ms,
                        hub_spawned_at_ms: now_hub,
                        agent: req.agent,
                        cwd: pf.lex_cwd.clone(),
                        git_root: pf.git_root.clone(),
                        tmux_target: tmux_target.clone(),
                        tmux_label: tmux_label.clone(),
                        model: effective_model.clone(),
                        effort: initial_effort.clone(),
                        service_tier: effective_tier.clone(),
                        agy_orchestrator: effective_orch.clone(),
                    },
                );
            }

            let remote_leg_sid = SessionId::new(format!("tmux-{}", local_pane.as_str()));
            let qualified_sid = qualify_host_session(&self.host_id, &remote_leg_sid);
            let qualified_pane = qualify_host_pane(&self.host_id, &local_pane);
            let session = SessionRecord {
                session_id: qualified_sid.clone(),
                agent: req.agent,
                custom_agent: None,
                pane: Some(qualified_pane.clone()),
                pane_resolution: PaneResolution::Env,
                cwd: Some(pf.lex_cwd.clone()),
                git_root: pf.git_root,
                model: effective_model.clone(),
                effort: initial_effort.clone(),
                state: SessionState::Starting,
                state_since_ms: now_hub,
                last_event_id: None,
                last_event_ms: now_hub,
                last_message: None,
                last_error: None,
                parent_session_id: None,
                is_subagent: false,
                subagent_count: 0,
                active_subagents: 0,
                stage: None,
                unread_inbox: 0,
                confidence: Confidence::Heuristic,
                tmux_target: Some(tmux_target.clone()),
                tmux_label: Some(tmux_label.clone()),
                discovered_only: true,
                transcript_path: None,
                metrics: None,
                host_id: Some(self.host_id.clone()),
                host_display_name: Some(display_name.to_string()),
                mux_kind: Some("tmux".to_string()),
                resume_id: None,
                suspended_at_ms: None,
                recovery: None,
                service_tier: effective_tier,
                agy_orchestrator: effective_orch,
                rollover_from: None,
                rollover_to: None,
            };
            let response = serde_json::json!({
                "session_id": qualified_sid,
                "pane_id": qualified_pane,
                "host_id": self.host_id,
                "tmux_target": tmux_target,
                "tmux_label": tmux_label,
                "window_name": win_label,
                "agent": req.agent,
                "model": effective_model,
                "effort": initial_effort,
                "cwd": pf.lex_cwd,
            });
            Ok(RemoteSpawnOutcome { session, response })
        })
    }

    fn stage_input_files<'a>(
        &'a self,
        files: &'a [(String, PathBuf)],
    ) -> BoxFuture<'a, Result<HashMap<PathBuf, String>, ApiError>> {
        Box::pin(async move {
            if files.is_empty() {
                return Ok(HashMap::new());
            }
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            let mut result = HashMap::with_capacity(files.len());
            for (raw_name, local_path) in files {
                let safe_name = validate_stage_filename(raw_name)?;
                let lp = local_path.clone();
                let bytes = tokio::task::spawn_blocking(move || fs::read(&lp))
                    .await
                    .map_err(|e| ApiError::internal(format!("read stage file join: {e}")))?
                    .map_err(|e| {
                        ApiError::bad_request(format!(
                            "cannot read input file {}: {e}",
                            local_path.display()
                        ))
                    })?;
                if bytes.is_empty() {
                    return Err(ApiError::bad_request(format!(
                        "input file {} is empty",
                        local_path.display()
                    )));
                }
                if bytes.len() > MAX_BRIDGE_STAGE_BYTES {
                    return Err(ApiError::bad_request(format!(
                        "input file {} exceeds 4 MiB bridge staging limit ({} bytes)",
                        local_path.display(),
                        bytes.len()
                    )));
                }
                let cache_key = (safe_name.clone(), bytes.len() as u64, fnv1a_64(&bytes));
                if let Some(hit) = self
                    .staged_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&cache_key)
                {
                    result.insert(local_path.clone(), hit.to_string());
                    continue;
                }

                let remote_path = self.stage_single_file(&safe_name, &bytes).await?;
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();
                self.staged_cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(cache_key, remote_path.clone());
                result.insert(local_path.clone(), remote_path);
            }
            Ok(result)
        })
    }

    fn probe_now(&self) -> BoxFuture<'_, Result<HostProbeOutcome, ApiError>> {
        Box::pin(async move {
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset_for_probe();
            let display = self
                .last_display_name
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let empty = HashSet::new();
            match self.run_sync_inner(&display, &empty, true).await {
                Ok(snap) => Ok(HostProbeOutcome {
                    host_id: self.host_id.clone(),
                    status: snap.host.status,
                    rtt_ms: snap.host.rtt_ms,
                    next_retry_ms: snap.host.next_retry_ms,
                    retry_paused: snap.host.retry_paused,
                    error: None,
                    snapshot: Some(snap),
                }),
                Err(err) => {
                    let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                    Ok(HostProbeOutcome {
                        host_id: self.host_id.clone(),
                        status: cb.status(),
                        rtt_ms: self.transport.rtt_ms(),
                        next_retry_ms: cb.next_retry_ms(),
                        retry_paused: cb.is_retry_paused(),
                        error: Some(err),
                        snapshot: None,
                    })
                }
            }
        })
    }

    fn rtt_ms(&self) -> Option<u64> {
        self.transport.rtt_ms()
    }

    fn sync_ms(&self) -> Option<u64> {
        let v = self.last_sync_ms.load(Ordering::Acquire);
        (v != RTT_UNSET).then_some(v)
    }

    fn next_retry_ms(&self) -> Option<u64> {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .next_retry_ms()
    }

    fn circuit_status(&self) -> HostStatus {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status()
    }

    fn is_retry_paused(&self) -> bool {
        self.circuit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_retry_paused()
    }

    fn set_retry_paused(&self, paused: bool) {
        let mut cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
        if paused {
            cb.pause_retry();
        } else {
            cb.reset_for_probe();
        }
    }

    fn capture_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        req: &'a CaptureRequest,
    ) -> BoxFuture<'a, Result<PanePreview, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                let req_owned = req.clone();
                let mut preview = self
                    .run_zellij_blocking(&self.io_sem, "capture", true, move |zj| {
                        zj.capture_pane(&pane, &req_owned)
                    })
                    .await?;
                preview.pane_id = qualify_host_pane(&self.host_id, &preview.pane_id);
                return Ok(preview);
            }
            validate_tmux_pane_id(local_pane)?;
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            let tmux_cmd = self.tmux_cmd_prefix();
            let pane_q = shell_single_quote(local_pane.as_str());
            let script = if let Some(before) = req.before_line {
                let limit = req.lines.clamp(1, MAX_FULL_CAPTURE_LINES);
                format!(
                    r##"{bootstrap}
SF_TAB=$(printf '\t')
SF_US=$(printf '\037')
PANE={pane_q}
META=$({tmux_cmd} display-message -p -t "$PANE" "#{{history_size}}${{SF_TAB}}#{{pane_height}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{pane_dead}}${{SF_TAB}}#{{pane_width}}${{SF_TAB}}#{{window_panes}}${{SF_TAB}}#{{session_attached}}" 2>&1) || {{ printf 'ERR:TMUX:%s\n' "$META"; exit 0; }}
printf 'META:%s\n' "$META"
META_US=$(printf '%s\n' "$META" | LC_ALL=C tr '\t' '\037')
IFS="$SF_US" read -r HS PH IM PD PW WP SA <<__SF_META_EOF__
$META_US
__SF_META_EOF__
TOT=$((HS + PH))
END_EXCL={before}
[ "$END_EXCL" -gt "$TOT" ] && END_EXCL=$TOT
if [ "$END_EXCL" -le 0 ]; then printf 'EMPTY:1\n'; exit 0; fi
START_IDX=$((END_EXCL - {limit}))
[ "$START_IDX" -lt 0 ] && START_IDX=0
TMUX_S=$((START_IDX - HS))
TMUX_E=$((END_EXCL - 1 - HS))
printf 'START_IDX:%s\n__SF_CAP_BODY__\n' "$START_IDX"
{tmux_cmd} capture-pane -p -t "$PANE" -S "$TMUX_S" -E "$TMUX_E" || exit 3
"##,
                    bootstrap = REMOTE_PATH_BOOTSTRAP,
                )
            } else {
                let limit = if req.all && req.lines == 0 {
                    MAX_FULL_CAPTURE_LINES
                } else {
                    req.lines.clamp(1, MAX_FULL_CAPTURE_LINES)
                };
                format!(
                    r##"{bootstrap}
SF_TAB=$(printf '\t')
SF_US=$(printf '\037')
PANE={pane_q}
META=$({tmux_cmd} display-message -p -t "$PANE" "#{{history_size}}${{SF_TAB}}#{{pane_height}}${{SF_TAB}}#{{pane_in_mode}}${{SF_TAB}}#{{pane_dead}}${{SF_TAB}}#{{pane_width}}${{SF_TAB}}#{{window_panes}}${{SF_TAB}}#{{session_attached}}" 2>&1) || {{ printf 'ERR:TMUX:%s\n' "$META"; exit 0; }}
printf 'META:%s\n' "$META"
META_US=$(printf '%s\n' "$META" | LC_ALL=C tr '\t' '\037')
IFS="$SF_US" read -r HS PH IM PD PW WP SA <<__SF_META_EOF__
$META_US
__SF_META_EOF__
TOT=$((HS + PH))
if [ "$TOT" -le {limit} ]; then START_IDX=0; S_ARG="-"; else START_IDX=$((TOT - {limit})); S_ARG=$((START_IDX - HS)); fi
printf 'START_IDX:%s\n__SF_CAP_BODY__\n' "$START_IDX"
{tmux_cmd} capture-pane -p -t "$PANE" -S "$S_ARG" || exit 3
"##,
                    bootstrap = REMOTE_PATH_BOOTSTRAP,
                )
            };

            let out = self
                .exec_remote_script(&script, self.transport.timeout())
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("bridge capture: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge {} capture failed: {}",
                        self.host_id,
                        out.stderr.trim()
                    ),
                ));
            }
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            parse_capture_pane_output(&self.host_id, local_pane, req, &out.stdout)
        })
    }

    fn resize_pane<'a>(
        &'a self,
        local_pane: &'a PaneId,
        cols: u16,
        rows: Option<u16>,
    ) -> BoxFuture<'a, Result<starfane_tmux::PaneResizeOutcome, ApiError>> {
        let cols = cols.clamp(60, 240);
        let rows = rows.map(|r| r.clamp(20, 80));
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                return Err(ApiError::bad_request("zellij pane resize is not supported"));
            }
            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let tmux = self.tmux.clone();
            let pane = local_pane.clone();
            tokio::task::spawn_blocking(move || tmux.resize_pane(&pane, cols, rows))
                .await
                .map_err(|e| ApiError::internal(format!("bridge resize join: {e}")))?
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge resize: {e}")))
        })
    }

    fn fetch_transcript<'a>(
        &'a self,
        remote_session: &'a SessionId,
        query: &'a TranscriptQuery,
    ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
        self.fetch_transcript_with_hint(remote_session, query, None)
    }

    fn fetch_transcript_with_hint<'a>(
        &'a self,
        remote_session: &'a SessionId,
        query: &'a TranscriptQuery,
        fallback_record: Option<&'a SessionRecord>,
    ) -> BoxFuture<'a, Result<TranscriptResponse, ApiError>> {
        let query = *query;
        let fallback_lookup = fallback_record.and_then(|rec| {
            let tp = rec.transcript_path.as_deref()?.trim();
            if tp.is_empty() || rec.agent.is_shell() {
                return None;
            }
            Some(RemoteSessionLookup {
                agent: rec.agent,
                remote_path: tp.to_string(),
                latest_stat: None,
                metrics: rec.metrics.clone(),
            })
        });
        Box::pin(async move {
            let now_ms = id::now_ms();
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, now_ms)?;
            }
            let (lookup, remote_home) = {
                let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                (
                    ds.session_lookup
                        .get(remote_session)
                        .cloned()
                        .or(fallback_lookup),
                    ds.remote_home.clone().unwrap_or_default(),
                )
            };
            let Some(info) = lookup else {
                return Ok(TranscriptResponse::none(None));
            };
            if remote_home.is_empty() {
                let mut r = TranscriptResponse::none(info.metrics);
                r.transcript_path = Some(info.remote_path);
                return Ok(r);
            }
            RemoteTranscriptMirror::validate_remote_transcript_path(
                &remote_home,
                &info.remote_path,
            )
            .map_err(ApiError::bad_request)?;

            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            let local_path = self
                .sync_transcript_to_local_cache(&remote_home, info.agent, &info.remote_path)
                .await
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge transcript {}: {e}", self.host_id),
                    )
                })?;
            if !local_path.is_file() {
                let mut r = TranscriptResponse::none(info.metrics);
                r.transcript_path = Some(info.remote_path);
                return Ok(r);
            }

            let mut resp = self
                .transcript_index
                .get_page_or_sync(info.agent, &local_path, query, info.metrics.clone(), now_ms)
                .unwrap_or_else(|| TranscriptResponse::none(info.metrics));
            resp.transcript_path = Some(info.remote_path);
            Ok(resp)
        })
    }

    fn dispatch_interactive<'a>(
        &'a self,
        _remote_session: Option<&'a SessionId>,
        local_pane: &'a PaneId,
        text: &'a str,
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<DeliveryReport, ApiError>> {
        Box::pin(async move {
            let clean_text = text.replace('\r', "");
            validate_interactive_text(&clean_text)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            let qualified = qualify_host_pane(&self.host_id, local_pane);

            if is_zellij_pane_id(local_pane.as_str()) {
                self.ensure_zellij_enabled()?;
                let effective_settle = adaptive_paste_settle_ms(settle_ms, &clean_text);
                let pane_check = local_pane.clone();
                let panes = self
                    .run_zellij_blocking(&self.interactive_sem, "dispatch_list", true, move |zj| {
                        zj.list_panes()
                    })
                    .await?;
                let Some(pane_info) = panes.into_iter().find(|p| p.pane_id == pane_check) else {
                    return Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(GateReport::from_checks(
                            vec![(GateCheck::PaneAlive, false)],
                            Some(format!("pane {qualified} not found")),
                        )),
                        pane: Some(qualified),
                        ack: None,
                    });
                };
                let gate = check_interactive_gate(&pane_info);
                if !gate.passed {
                    return Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(gate),
                        pane: Some(qualified),
                        ack: None,
                    });
                }
                let pane_paste = local_pane.clone();
                let payload = clean_text.clone();
                self.run_zellij_blocking(
                    &self.interactive_sem,
                    "dispatch_paste",
                    false,
                    move |zj| {
                        zj.paste_interactive_text(&pane_paste, &payload)?;
                        if effective_settle > 0 {
                            thread::sleep(Duration::from_millis(effective_settle));
                        }
                        zj.submit_enter(&pane_paste)
                    },
                )
                .await?;
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .tail_cache
                    .remove(local_pane);
                return Ok(DeliveryReport {
                    level: DeliveryLevel::L2Inject,
                    status: DeliveryStatus::Delivered,
                    gate: Some(gate),
                    pane: Some(qualified),
                    ack: Some(format!("bridge:{}:confirmed", self.host_id)),
                });
            }

            validate_tmux_pane_id(local_pane)?;
            let known_agent = self
                .discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pane_agent
                .get(local_pane)
                .copied();
            let effective_settle = adaptive_paste_settle_ms(settle_ms, &clean_text);

            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;

            // Step 1: Query live tmux pane state via `starfane-tmux`, exit copy-mode if needed,
            // and enforce `check_interactive_gate` + startup modal guard!
            let tmux = self.tmux.clone();
            let pane_for_gate = local_pane.clone();
            let gate_step = tokio::task::spawn_blocking(move || -> Result<_, TmuxError> {
                let mut panes = tmux.list_panes()?;
                let Some(mut pane_info) =
                    panes.iter().find(|p| p.pane_id == pane_for_gate).cloned()
                else {
                    return Ok(Err(GateReport::from_checks(
                        vec![(GateCheck::PaneAlive, false)],
                        Some(format!("pane {pane_for_gate} not found")),
                    )));
                };
                if pane_info.in_mode {
                    let _ = tmux.exit_copy_mode(&pane_for_gate);
                    panes = tmux.list_panes()?;
                    if let Some(updated) = panes.into_iter().find(|p| p.pane_id == pane_for_gate) {
                        pane_info = updated;
                    }
                }
                let gate = check_interactive_gate(&pane_info);
                if !gate.passed {
                    return Ok(Err(gate));
                }
                let pre_screen = tmux
                    .capture_visible_screen(&pane_for_gate)
                    .unwrap_or_default();
                if let Some(ag) = known_agent {
                    if let Some(modal_reason) = detect_blocking_startup_prompt(ag, &pre_screen) {
                        let mut checks = gate.checks;
                        checks.push((GateCheck::InputEmpty, false));
                        return Ok(Err(GateReport::from_checks(
                            checks,
                            Some(modal_reason.to_string()),
                        )));
                    }
                }
                Ok(Ok((gate, pre_screen, pane_info.current_command)))
            })
            .await
            .map_err(|e| ApiError::internal(format!("bridge dispatch gate join: {e}")))?
            .map_err(|e| {
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), e.to_string());
                ApiError::new(ErrorCode::Unavailable, format!("bridge dispatch gate: {e}"))
            })?;

            let (gate, pre_screen, _pane_cmd) = match gate_step {
                Ok(v) => v,
                Err(failed_gate) => {
                    return Ok(DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(failed_gate),
                        pane: Some(qualified),
                        ack: None,
                    });
                }
            };

            // Step 2: Base64-safe bracketed paste + adaptive settle + Enter (zero reliance on raw `stdin`).
            let text_b64 = encode_base64(clean_text.as_bytes());
            let tmux_cmd = self.tmux_cmd_prefix();
            let pane_q = shell_single_quote(local_pane.as_str());
            let settle_cmd = if effective_settle == 0 {
                "true".to_string()
            } else {
                format!(
                    "sleep {:.3} 2>/dev/null || sleep 1",
                    effective_settle as f64 / 1000.0
                )
            };
            let inject_script = format!(
                r#"{bootstrap}{crypto}
umask 077
PANE={pane_q}
TMP=$(mktemp "${{TMPDIR:-/tmp}}/sf-in.XXXXXX") || exit 10
if ! sf_b64_dec > "$TMP" <<'__SF_IN_B64__'
{text_b64}
__SF_IN_B64__
then
  rm -f "$TMP" 2>/dev/null || true
  exit 11
fi
BUF="sf_br_$$_$(date +%s)"
if ! {tmux_cmd} load-buffer -b "$BUF" "$TMP"; then
  rm -f "$TMP" 2>/dev/null || true
  exit 12
fi
rm -f "$TMP" 2>/dev/null || true
if ! {tmux_cmd} paste-buffer -d -p -b "$BUF" -t "$PANE" </dev/null; then
  {tmux_cmd} delete-buffer -b "$BUF" </dev/null 2>/dev/null || true
  exit 13
fi
{settle_cmd}
{tmux_cmd} send-keys -t "$PANE" C-m </dev/null || exit 14
sleep 0.08 2>/dev/null || true
POST_CY=$({tmux_cmd} display-message -p -t "$PANE" '#{{cursor_y}}' 2>/dev/null || printf '0')
printf 'POST_CY:%s\n__SF_POST__\n' "$POST_CY"
{tmux_cmd} capture-pane -p -t "$PANE" 2>/dev/null || true
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                crypto = REMOTE_BRIDGE_CRYPTO_FN,
            );

            let out = self
                .exec_remote_script(
                    &inject_script,
                    self.transport.timeout().max(Duration::from_secs(12)),
                )
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(ErrorCode::Unavailable, format!("bridge inject: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge {} dispatch failed (exit {:?}): {}",
                        self.host_id,
                        out.code,
                        out.stderr.trim()
                    ),
                ));
            }

            // Step 3: Post-injection stuck-paste check & C-m retry when targeting a TUI agent.
            if let Some(ag) = known_agent
                .filter(|a| matches!(a, AgentKind::Claude | AgentKind::Codex | AgentKind::Agy))
            {
                let first = out.stdout.lines().next().unwrap_or("");
                let cy = first
                    .strip_prefix("POST_CY:")
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(0);
                let post_screen = out
                    .stdout
                    .split_once("__SF_POST__\n")
                    .map(|(_, rest)| rest)
                    .unwrap_or("");
                if !pre_screen.trim().is_empty()
                    && is_paste_stuck_in_prompt(ag, &pre_screen, post_screen, cy, &clean_text)
                {
                    let retry_script = format!(
                        "{bootstrap}sleep 0.22 2>/dev/null || true\n{tmux_cmd} send-keys -t {pane_q} C-m </dev/null || true\n",
                        bootstrap = REMOTE_PATH_BOOTSTRAP,
                    );
                    let _ = self
                        .exec_remote_script(&retry_script, self.transport.timeout())
                        .await;
                }
            }

            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .tail_cache
                .remove(local_pane);

            Ok(DeliveryReport {
                level: DeliveryLevel::L2Inject,
                status: DeliveryStatus::Delivered,
                gate: Some(gate),
                pane: Some(qualified),
                ack: Some(format!("bridge:{}:confirmed", self.host_id)),
            })
        })
    }

    fn focus_pane<'a>(
        &'a self,
        _remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                let outcome = self
                    .run_zellij_blocking(&self.interactive_sem, "focus", false, move |zj| {
                        zj.focus_pane(&pane)
                    })
                    .await?;
                return Ok(serde_json::json!({
                    "focused": true,
                    "session_name": outcome.session_name,
                    "tmux_target": outcome.tmux_target,
                    "bridge_provider": self.bridge_provider,
                }));
            }
            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let tmux = self.tmux.clone();
            let pane = local_pane.clone();
            let outcome = tokio::task::spawn_blocking(move || tmux.focus_pane(&pane))
                .await
                .map_err(|e| ApiError::internal(format!("bridge focus join: {e}")))?
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge focus: {e}")))?;
            Ok(serde_json::json!({
                "focused": true,
                "session_name": outcome.session_name,
                "tmux_target": outcome.tmux_target,
                "bridge_provider": self.bridge_provider,
            }))
        })
    }

    fn close_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                self.run_zellij_blocking(&self.interactive_sem, "close", false, move |zj| {
                    zj.kill_pane(&pane)
                })
                .await?;
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .evict_pane(local_pane, id::now_ms());
                return Ok(serde_json::json!({
                    "closed": true,
                    "session_id": remote_session,
                    "pane": local_pane,
                }));
            }
            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let tmux = self.tmux.clone();
            let pane = local_pane.clone();
            tokio::task::spawn_blocking(move || tmux.kill_pane(&pane))
                .await
                .map_err(|e| ApiError::internal(format!("bridge close join: {e}")))?
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge close: {e}")))?;
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .evict_pane(local_pane, id::now_ms());
            Ok(serde_json::json!({
                "closed": true,
                "session_id": remote_session,
                "pane": local_pane,
            }))
        })
    }

    fn suspend_pane<'a>(
        &'a self,
        _remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        cwd: Option<&'a str>,
        waiter_script: &'a str,
        _allow_fresh: bool,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        Box::pin(async move {
            if waiter_script.trim().is_empty() {
                return Err(ApiError::bad_request(
                    "suspend waiter script cannot be empty",
                ));
            }
            if is_zellij_pane_id(local_pane.as_str()) {
                let qualified = qualify_host_pane(&self.host_id, local_pane);
                let pane_name = {
                    let ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                    ds.last_sessions
                        .iter()
                        .find(|s| s.pane.as_ref() == Some(&qualified))
                        .and_then(|s| s.tmux_label.clone().or_else(|| s.tmux_target.clone()))
                };
                let req = SuspendPaneReq {
                    pane: local_pane.clone(),
                    cwd: cwd
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    pane_name,
                    waiter_script: waiter_script.to_string(),
                    resume_argv: zellij_suspend_resume_argv(waiter_script),
                };
                let new_pane = self
                    .run_zellij_blocking(&self.interactive_sem, "suspend", false, move |zj| {
                        zj.suspend_pane(&req)
                    })
                    .await?;
                let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
                ds.clear_pane_cache(local_pane);
                if &new_pane != local_pane {
                    ds.clear_pane_cache(&new_pane);
                }
                return Ok(new_pane);
            }
            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let tmux = self.tmux.clone();
            let req = SuspendPaneReq {
                pane: local_pane.clone(),
                cwd: cwd
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                pane_name: None,
                waiter_script: waiter_script.to_string(),
                resume_argv: Vec::new(),
            };
            tokio::task::spawn_blocking(move || tmux.suspend_pane(&req))
                .await
                .map_err(|e| ApiError::internal(format!("bridge suspend join: {e}")))?
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("bridge suspend: {e}"))
                })?;
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_pane_cache(local_pane);
            Ok(local_pane.clone())
        })
    }

    fn wake_suspended_pane<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
    ) -> BoxFuture<'a, Result<PaneId, ApiError>> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                let req = WakePaneReq {
                    pane: local_pane.clone(),
                    cwd: None,
                    pane_name: None,
                    resume_argv: Vec::new(),
                };
                let woke = self
                    .run_zellij_blocking(&self.interactive_sem, "wake", false, move |zj| {
                        zj.wake_suspended_pane(&req)
                    })
                    .await?;
                self.discovery
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear_pane_cache(&woke);
                return Ok(woke);
            }
            self.send_key(remote_session, local_pane, "Enter").await?;
            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_pane_cache(local_pane);
            Ok(local_pane.clone())
        })
    }

    fn respawn_session_in_place<'a>(
        &'a self,
        local_pane: &'a PaneId,
        cwd: Option<&'a str>,
        agent: AgentKind,
        argv: &'a [String],
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let cwd_owned = cwd.map(str::to_string);
        let argv_owned = argv.to_vec();
        let dsh_bin_cfg = self.agent_bin(AgentKind::Dsh).trim().to_string();
        Box::pin(async move {
            validate_tmux_pane_id(local_pane)?;
            if argv_owned.is_empty() {
                return Err(ApiError::bad_request(
                    "respawn_session_in_place requires non-empty argv",
                ));
            }
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let mut argv = argv_owned;
            if agent == AgentKind::Dsh {
                let rel = dsh_bridge_rel_path();
                let probe = build_remote_dsh_probe_script(&dsh_bin_cfg, &rel);
                let pf_out = self
                    .exec_remote_script(&probe, self.transport.timeout())
                    .await
                    .map_err(|e| {
                        ApiError::new(ErrorCode::Unavailable, format!("bridge dsh probe: {e}"))
                    })?
                    .into_utf8_lossy();
                let (dsh_bin, node_bin, rhome, ready) =
                    parse_remote_dsh_probe_output(&pf_out.stdout);
                if dsh_bin.is_empty() {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("dsh binary not found on remote host {}", self.host_id),
                    ));
                }
                if !argv.iter().any(|a| a == "--bin") && argv.len() >= 2 && argv[1] == "dsh-session"
                {
                    argv.insert(2, "--bin".into());
                    argv.insert(3, dsh_bin);
                }
                if !node_bin.is_empty() && !rhome.is_empty() {
                    let bridge_abs = format!("{}/{}", rhome.trim_end_matches('/'), rel);
                    if !ready {
                        self.stage_remote_dsh_bridge_chunked(&bridge_abs).await?;
                    }
                    argv = rewrite_dsh_argv_for_node_bridge(argv, &node_bin, &bridge_abs);
                }
            }
            let tmux = self.tmux_cmd_prefix();
            let script =
                build_remote_respawn_pane_script(&tmux, local_pane, cwd_owned.as_deref(), &argv);
            let out = self
                .exec_remote_script(&script, self.transport.timeout())
                .await
                .map_err(|e| {
                    ApiError::new(ErrorCode::Unavailable, format!("bridge respawn-pane: {e}"))
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("bridge respawn-pane failed: {}", out.stderr.trim()),
                ));
            }
            let now_hub = id::now_ms();
            let mut remote_spawn_ms = now_hub;
            let mut meta_target = String::new();
            let mut meta_label = String::new();
            for line in out.stdout.lines() {
                if let Some(v) = line.strip_prefix("SPAWN_MS=") {
                    if let Ok(ms) = v.trim().parse::<u64>() {
                        if ms > 0 {
                            remote_spawn_ms = ms;
                        }
                    }
                } else if let Some(v) = line.strip_prefix("PANE_META=") {
                    let cols = starfane_tmux::split_tmux_fields(v.trim_end_matches(['\r', '\n']));
                    if let Some(t) = cols.first() {
                        meta_target = t.trim().to_string();
                    }
                    if let Some(l) = cols.get(1) {
                        meta_label = l.trim().to_string();
                    }
                }
            }
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            let prev = ds.spawned_panes.get(local_pane).cloned();
            let git_root = prev.as_ref().and_then(|m| m.git_root.clone());
            let fallback_cwd = prev.as_ref().map(|m| m.cwd.clone()).unwrap_or_default();
            if meta_target.is_empty() {
                meta_target = prev
                    .as_ref()
                    .map(|m| m.tmux_target.clone())
                    .unwrap_or_default();
            }
            if meta_label.is_empty() {
                meta_label = prev
                    .as_ref()
                    .map(|m| m.tmux_label.clone())
                    .unwrap_or_default();
            }
            ds.clear_pane_cache(local_pane);
            ds.pane_first_seen_remote_ms
                .insert(local_pane.clone(), remote_spawn_ms);
            ds.pane_birth_remote_ms
                .insert(local_pane.clone(), remote_spawn_ms);
            ds.pane_agent.insert(local_pane.clone(), agent);
            ds.spawned_panes.insert(
                local_pane.clone(),
                SshSpawnedPaneMeta {
                    remote_spawned_at_ms: remote_spawn_ms,
                    hub_spawned_at_ms: now_hub,
                    agent,
                    cwd: cwd_owned.unwrap_or(fallback_cwd),
                    git_root,
                    tmux_target: meta_target,
                    tmux_label: meta_label,
                    model: None,
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                },
            );
            Ok(())
        })
    }

    fn spawn_resumed_window<'a>(
        &'a self,
        tmux_session: &'a str,
        window_name: &'a str,
        cwd: Option<&'a str>,
        agent: AgentKind,
        resume_argv: &'a [String],
    ) -> BoxFuture<'a, Result<(PaneId, String, String), ApiError>> {
        let sess_owned = tmux_session.to_string();
        let win_owned = window_name.to_string();
        let cwd_owned = cwd.map(str::to_string);
        let argv_owned = resume_argv.to_vec();
        let dsh_bin_cfg = self.agent_bin(AgentKind::Dsh).trim().to_string();
        Box::pin(async move {
            if argv_owned.is_empty() {
                return Err(ApiError::bad_request(
                    "spawn_resumed_window requires non-empty resume_argv",
                ));
            }
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let mut argv = argv_owned;
            if agent == AgentKind::Dsh {
                let rel = dsh_bridge_rel_path();
                let probe = build_remote_dsh_probe_script(&dsh_bin_cfg, &rel);
                let pf_out = self
                    .exec_remote_script(&probe, self.transport.timeout())
                    .await
                    .map_err(|e| {
                        ApiError::new(ErrorCode::Unavailable, format!("bridge dsh probe: {e}"))
                    })?
                    .into_utf8_lossy();
                let (dsh_bin, node_bin, rhome, ready) =
                    parse_remote_dsh_probe_output(&pf_out.stdout);
                if dsh_bin.is_empty() {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("dsh binary not found on remote host {}", self.host_id),
                    ));
                }
                if !argv.iter().any(|a| a == "--bin") && argv.len() >= 2 && argv[1] == "dsh-session"
                {
                    argv.insert(2, "--bin".into());
                    argv.insert(3, dsh_bin);
                }
                if !node_bin.is_empty() && !rhome.is_empty() {
                    let bridge_abs = format!("{}/{}", rhome.trim_end_matches('/'), rel);
                    if !ready {
                        self.stage_remote_dsh_bridge_chunked(&bridge_abs).await?;
                    }
                    argv = rewrite_dsh_argv_for_node_bridge(argv, &node_bin, &bridge_abs);
                }
            }
            let tmux = self.tmux_cmd_prefix();
            let script = build_remote_spawn_resumed_window_script(
                &tmux,
                &sess_owned,
                &win_owned,
                cwd_owned.as_deref(),
                &argv,
            );
            let out = self
                .exec_remote_script(&script, self.transport.timeout())
                .await
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge spawn_resumed_window: {e}"),
                    )
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("bridge spawn_resumed_window failed: {}", out.stderr.trim()),
                ));
            }
            let now_hub = id::now_ms();
            let (remote_spawn_ms, pane_id, tmux_target, tmux_label) =
                parse_remote_spawn_out(&out.stdout, now_hub)?;
            let mut ds = self.discovery.lock().unwrap_or_else(|p| p.into_inner());
            ds.clear_pane_cache(&pane_id);
            ds.pane_first_seen_remote_ms
                .insert(pane_id.clone(), remote_spawn_ms);
            ds.pane_birth_remote_ms
                .insert(pane_id.clone(), remote_spawn_ms);
            ds.pane_agent.insert(pane_id.clone(), agent);
            ds.spawned_panes.insert(
                pane_id.clone(),
                SshSpawnedPaneMeta {
                    remote_spawned_at_ms: remote_spawn_ms,
                    hub_spawned_at_ms: now_hub,
                    agent,
                    cwd: cwd_owned.unwrap_or_default(),
                    git_root: None,
                    tmux_target: tmux_target.clone(),
                    tmux_label: tmux_label.clone(),
                    model: None,
                    effort: None,
                    service_tier: None,
                    agy_orchestrator: None,
                },
            );
            Ok((pane_id, tmux_target, tmux_label))
        })
    }

    fn send_key<'a>(
        &'a self,
        remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let keys = vec![key.to_string()];
        Box::pin(async move {
            self.send_keys_and_text(remote_session, local_pane, &keys, None, false)
                .await
        })
    }

    fn send_keys_and_text<'a>(
        &'a self,
        _remote_session: &'a SessionId,
        local_pane: &'a PaneId,
        keys: &'a [String],
        text: Option<&'a str>,
        submit_text: bool,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let keys_owned = keys.to_vec();
        let text_owned = text
            .map(|raw| raw.replace('\r', ""))
            .filter(|t| !t.is_empty());
        Box::pin(async move {
            if keys_owned.len() > 16 {
                return Err(ApiError::bad_request("too many interactive keys (max 16)"));
            }
            if keys_owned.is_empty() && text_owned.is_none() {
                return Err(ApiError::bad_request(
                    "interactive key request requires at least one key or non-empty text",
                ));
            }
            for k in &keys_owned {
                validate_interactive_key(k).map_err(|e| ApiError::bad_request(e.to_string()))?;
            }
            if let Some(ref t) = text_owned {
                validate_interactive_text(t).map_err(|e| ApiError::bad_request(e.to_string()))?;
                if t.chars().count() > 2000 {
                    return Err(ApiError::bad_request(
                        "interactive Write-in text exceeds 2000 chars",
                    ));
                }
            }
            if is_zellij_pane_id(local_pane.as_str()) {
                let pane = local_pane.clone();
                let keys_zj = keys_owned;
                let txt_zj = text_owned;
                self.run_zellij_blocking(&self.interactive_sem, "send_key", false, move |zj| {
                    for (idx, k) in keys_zj.iter().enumerate() {
                        zj.send_key(&pane, k)?;
                        if idx + 1 < keys_zj.len() {
                            thread::sleep(Duration::from_millis(35));
                        }
                    }
                    if let Some(ref t) = txt_zj {
                        if !keys_zj.is_empty() {
                            thread::sleep(Duration::from_millis(90));
                        }
                        zj.paste_interactive_text(&pane, t)?;
                        if submit_text {
                            thread::sleep(Duration::from_millis(120));
                            zj.submit_enter(&pane)?;
                        }
                    }
                    Ok(())
                })
                .await?;
                return Ok(());
            }

            validate_tmux_pane_id(local_pane)?;
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let tmux = self.tmux.clone();
            let pane = local_pane.clone();
            tokio::task::spawn_blocking(move || -> Result<(), TmuxError> {
                let panes = tmux.list_panes()?;
                if let Some(p) = panes.iter().find(|p| p.pane_id == pane) {
                    if p.in_mode {
                        let _ = tmux.exit_copy_mode(&pane);
                    }
                }
                for (idx, k) in keys_owned.iter().enumerate() {
                    tmux.send_key(&pane, k)?;
                    if idx + 1 < keys_owned.len() {
                        thread::sleep(Duration::from_millis(35));
                    }
                }
                Ok(())
            })
            .await
            .map_err(|e| ApiError::internal(format!("bridge send_key join: {e}")))?
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge send_key: {e}")))?;

            if let Some(ref t) = text_owned {
                let b64 = encode_base64(t.as_bytes());
                let tmux_cmd = self.tmux_cmd_prefix();
                let pane_q = shell_single_quote(local_pane.as_str());
                let submit_line = if submit_text {
                    format!(
                        "sleep 0.12 2>/dev/null || true\n{tmux_cmd} send-keys -t {pane_q} C-m </dev/null"
                    )
                } else {
                    "true".to_string()
                };
                let script = format!(
                    r#"{bootstrap}{crypto}
TMP=$(mktemp "${{TMPDIR:-/tmp}}/sf-wk.XXXXXX") || exit 10
sf_b64_dec > "$TMP" <<'__SF_WK_B64__'
{b64}
__SF_WK_B64__
BUF="sf_wk_$$_$(date +%s)"
{tmux_cmd} load-buffer -b "$BUF" "$TMP" || {{ rm -f "$TMP"; exit 11; }}
rm -f "$TMP" 2>/dev/null || true
{tmux_cmd} paste-buffer -d -p -b "$BUF" -t {pane_q} </dev/null || exit 12
{submit_line}
"#,
                    bootstrap = REMOTE_PATH_BOOTSTRAP,
                    crypto = REMOTE_BRIDGE_CRYPTO_FN,
                );
                let out = self
                    .exec_remote_script(&script, self.transport.timeout())
                    .await
                    .map_err(|e| {
                        ApiError::new(ErrorCode::Unavailable, format!("bridge write-in: {e}"))
                    })?;
                if !out.success() {
                    return Err(ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge write-in failed: {}", out.stderr.trim()),
                    ));
                }
            }

            self.discovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .tail_cache
                .remove(local_pane);
            Ok(())
        })
    }

    fn is_pane_user_watching<'a>(
        &'a self,
        local_pane: &'a PaneId,
        inactive_secs: u64,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if is_zellij_pane_id(local_pane.as_str()) {
                if !self.zellij_enabled {
                    return true;
                }
                let target = local_pane.clone();
                let res = self
                    .run_zellij_blocking(&self.io_sem, "watch_probe", true, move |zj| {
                        let panes = zj.list_panes()?;
                        let Some(pane) = panes.into_iter().find(|p| p.pane_id == target) else {
                            return Ok(true);
                        };
                        let clients = zj.list_clients()?;
                        Ok(is_user_watching(
                            &pane,
                            &clients,
                            id::now_ms() / 1_000,
                            inactive_secs,
                        ))
                    })
                    .await;
                return res.unwrap_or(true);
            }
            if validate_tmux_pane_id(local_pane).is_err() {
                return true;
            }
            let Ok(_permit) = self.io_sem.clone().acquire_owned().await else {
                return true;
            };
            let pane_fmt = shell_single_quote(starfane_tmux::PANE_FORMAT);
            let client_fmt = shell_single_quote(starfane_tmux::CLIENT_FORMAT);
            let script = format!(
                concat!(
                    "{bootstrap}",
                    "printf '__SF_WATCH_NOW_BEGIN__\\n'\ndate +%s\nprintf '__SF_WATCH_NOW_END__\\n'\n",
                    "printf '__SF_WATCH_PANE_BEGIN__\\n'\n{tmux} list-panes -a -F {pane_fmt} 2>/dev/null\nPANE_RC=$?\nprintf '__SF_WATCH_PANE_END__\\n'\nprintf '__SF_WATCH_PANE_RC__%d\\n' \"$PANE_RC\"\n",
                    "printf '__SF_WATCH_CLIENTS_BEGIN__\\n'\n{tmux} list-clients -F {client_fmt} 2>/dev/null\nCLIENTS_RC=$?\nprintf '__SF_WATCH_CLIENTS_END__\\n'\nprintf '__SF_WATCH_CLIENTS_RC__%d\\n' \"$CLIENTS_RC\"\n",
                ),
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                tmux = self.tmux_cmd_prefix(),
                pane_fmt = pane_fmt,
                client_fmt = client_fmt,
            );
            let Ok(out) = self
                .exec_remote_script(&script, self.transport.timeout())
                .await
            else {
                return true;
            };
            if !out.success() {
                return true;
            }
            parse_ssh_watch_probe(&out.into_utf8_lossy().stdout, local_pane, inactive_secs)
        })
    }

    fn auto_restore_on_reboot(&self) -> bool {
        self.auto_restore_on_reboot
    }

    fn probe_agent_versions(
        &self,
    ) -> BoxFuture<'_, Result<crate::core::agent_upgrade::RawHostAgentProbe, ApiError>> {
        let overrides = crate::core::agent_upgrade::AgentBinOverrides {
            claude: self.agent_bin(AgentKind::Claude).to_string(),
            codex: self.agent_bin(AgentKind::Codex).to_string(),
            agy: self.agent_bin(AgentKind::Agy).to_string(),
            dsh: self.agent_bin(AgentKind::Dsh).to_string(),
        };
        Box::pin(async move {
            let script = crate::core::agent_upgrade::build_agent_probe_script(&overrides);
            let out = self
                .exec_remote_script(&script, Duration::from_secs(12))
                .await
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge agent version probe: {e}"),
                    )
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge agent version probe failed (exit {:?}): {}",
                        out.code,
                        out.stderr.trim()
                    ),
                ));
            }
            Ok(crate::core::agent_upgrade::parse_agent_probe_output(
                &out.stdout,
            ))
        })
    }

    fn run_agent_upgrade_script<'a>(
        &'a self,
        script: &'a str,
        timeout: Duration,
        on_log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let script_owned = script.to_string();
        Box::pin(async move {
            let out = self
                .exec_remote_script(&script_owned, timeout)
                .await
                .map_err(|e| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge agent upgrade failed: {e}"),
                    )
                })?
                .into_utf8_lossy();
            if !out.stdout.is_empty() {
                on_log(&out.stdout);
            }
            if !out.stderr.is_empty() {
                on_log(&out.stderr);
            }
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("bridge agent upgrade exited with code {:?}", out.code),
                ));
            }
            Ok(())
        })
    }

    fn capture_backup_snapshot<'a>(
        &'a self,
        hints: &'a HashMap<PaneId, PaneAgentHint>,
        exclude: &'a [String],
        now_ms: u64,
    ) -> BoxFuture<'a, Result<TmuxBackupSnapshot, ApiError>> {
        let mut local_hints: HashMap<PaneId, PaneAgentHint> = HashMap::with_capacity(hints.len());
        for (pane, hint) in hints {
            let (prefix, local) = split_host_prefix(pane.as_str());
            if prefix.is_some_and(|p| p != self.host_id.as_str()) {
                continue;
            }
            if !local.is_empty() {
                local_hints.insert(PaneId::new(local), hint.clone());
            }
        }
        let exclude_owned = exclude.to_vec();
        Box::pin(async move {
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;
            let tmux = self.tmux.clone();
            let zellij = self.zellij.clone();
            let zellij_enabled = self.zellij_enabled;
            tokio::task::spawn_blocking(move || -> Result<TmuxBackupSnapshot, TmuxError> {
                let windows = tmux.list_windows().unwrap_or_default();
                let panes = tmux.list_panes().unwrap_or_default();
                let clients = tmux.list_clients().unwrap_or_default();
                let mut snap = build_snapshot(
                    &windows,
                    &panes,
                    &clients,
                    &local_hints,
                    &exclude_owned,
                    now_ms,
                );
                if zellij_enabled {
                    if let Ok(zj) = capture_zellij_backup_sessions(&zellij, &local_hints) {
                        snap.zellij_sessions = zj;
                    }
                }
                Ok(snap)
            })
            .await
            .map_err(|e| ApiError::internal(format!("bridge backup join: {e}")))?
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge backup: {e}")))
        })
    }

    fn restore_backup_snapshot<'a>(
        &'a self,
        snap: &'a TmuxBackupSnapshot,
        opts: &'a RestoreOptions,
    ) -> BoxFuture<'a, Result<RestoreReport, ApiError>> {
        let snap_owned = snap.clone();
        let opts_owned = opts.clone();
        Box::pin(async move {
            let _permit = self
                .interactive_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge interactive semaphore closed"))?;
            let tmux = self.tmux.clone();
            let zellij = self.zellij.clone();
            let zellij_enabled = self.zellij_enabled;
            tokio::task::spawn_blocking(move || -> Result<RestoreReport, TmuxError> {
                let mut report = if snap_owned.sessions.is_empty() {
                    match tmux.restore_snapshot(&snap_owned, &opts_owned) {
                        Ok(r) => r,
                        Err(e) if e.is_no_server() && !snap_owned.zellij_sessions.is_empty() => {
                            RestoreReport {
                                dry_run: opts_owned.dry_run,
                                ..Default::default()
                            }
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    tmux.restore_snapshot(&snap_owned, &opts_owned)?
                };
                if zellij_enabled && !snap_owned.zellij_sessions.is_empty() {
                    let (restored, skipped, warns) =
                        restore_zellij_sessions(&zellij, &snap_owned.zellij_sessions, &opts_owned);
                    report.restored_zellij_sessions = restored;
                    report.skipped_zellij_sessions = skipped;
                    report.zellij_warnings.extend(warns);
                }
                Ok(report)
            })
            .await
            .map_err(|e| ApiError::internal(format!("bridge restore join: {e}")))?
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("bridge restore: {e}")))
        })
    }

    fn read_remote_file<'a>(
        &'a self,
        raw_path: &'a str,
        allowed_roots: &'a [String],
        offset: u64,
        max_bytes: usize,
        list_dir: bool,
    ) -> BoxFuture<'a, Result<RemoteFileRead, ApiError>> {
        let req_json = serde_json::json!({
            "path": raw_path,
            "roots": allowed_roots,
            "offset": offset,
            "max_bytes": max_bytes,
            "list_dir": list_dir,
        });
        let req_b64 = encode_base64(&serde_json::to_vec(&req_json).unwrap_or_default());
        Box::pin(async move {
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            // Pass request JSON via Base64 heredoc AND Base64-encode output so `read_remote_file`
            // works cleanly even over non-8-bit-clean / non-stdin terminal bridges!
            let py_q = shell_single_quote(REMOTE_FILE_READ_PY);
            let script = format!(
                r#"{bootstrap}{crypto}
REQ_TMP=$(mktemp "${{TMPDIR:-/tmp}}/sf-rf-req.XXXXXX") || exit 10
OUT_TMP=$(mktemp "${{TMPDIR:-/tmp}}/sf-rf-out.XXXXXX") || {{ rm -f "$REQ_TMP"; exit 10; }}
sf_b64_dec > "$REQ_TMP" <<'__SF_RF_REQ__'
{req_b64}
__SF_RF_REQ__
if command -v python3 >/dev/null 2>&1; then
  python3 -c {py_q} < "$REQ_TMP" > "$OUT_TMP"
elif command -v python >/dev/null 2>&1; then
  python -c {py_q} < "$REQ_TMP" > "$OUT_TMP"
else
  printf '{{"ok":false,"code":"unavailable","msg":"python3 is required on remote host for file preview"}}\n' > "$OUT_TMP"
fi
rm -f "$REQ_TMP" 2>/dev/null || true
printf '__SF_RF_B64_BEGIN__\n'
base64 < "$OUT_TMP" 2>/dev/null || openssl base64 -e < "$OUT_TMP"
rm -f "$OUT_TMP" 2>/dev/null || true
printf '\n__SF_RF_B64_END__\n'
"#,
                bootstrap = REMOTE_PATH_BOOTSTRAP,
                crypto = REMOTE_BRIDGE_CRYPTO_FN,
                py_q = py_q,
                req_b64 = req_b64,
            );

            let out = self
                .exec_remote_script(&script, Duration::from_secs(20))
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge {} file read failed: {e}", self.host_id),
                    )
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge {} file read failed (exit {:?}): {}",
                        self.host_id,
                        out.code,
                        out.stderr.trim()
                    ),
                ));
            }
            let Some((_, after_begin)) = out.stdout.split_once("__SF_RF_B64_BEGIN__") else {
                return Err(ApiError::internal("bridge file read missing begin marker"));
            };
            let Some((b64_body, _)) = after_begin.split_once("__SF_RF_B64_END__") else {
                return Err(ApiError::internal("bridge file read missing end marker"));
            };
            let raw_stdout = decode_base64(b64_body)
                .map_err(|e| ApiError::internal(format!("bridge file read base64 decode: {e}")))?;

            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            parse_remote_file_read_output(&raw_stdout, &out.stderr)
        })
    }

    fn session_files<'a>(
        &'a self,
        session: &'a SessionRecord,
        query: Option<&'a str>,
        grep: Option<&'a str>,
        regex: bool,
        path_prefix: Option<&'a str>,
        limit: usize,
    ) -> BoxFuture<'a, Result<SessionFilesResponse, ApiError>> {
        let sid = session.session_id.clone();
        let host_id = self.host_id.0.clone();
        let clean_query = crate::core::workspace_files::normalize_file_query(query.unwrap_or(""));
        let grep_owned = grep.map(str::to_string);
        let prefix_owned = path_prefix.map(str::to_string);
        let root_opt = resolve_remote_session_roots(session).into_iter().next();
        let has_git_root = session
            .git_root
            .as_deref()
            .and_then(crate::core::workspace_files::validate_workspace_root)
            .is_some();
        Box::pin(async move {
            let eff_limit = limit.clamp(1, crate::core::workspace_files::MAX_WORKSPACE_FILES_LIMIT);
            let clean_grep = match grep_owned.as_deref() {
                Some(g) => crate::core::workspace_files::validate_grep_pattern(g)?,
                None => None,
            };
            let clean_prefix = match prefix_owned.as_deref() {
                Some(p) => crate::core::workspace_files::validate_workspace_path_prefix(p)?,
                None => None,
            };
            let Some(root) = root_opt else {
                return Ok(SessionFilesResponse {
                    session_id: sid,
                    host_id,
                    is_remote: true,
                    root: None,
                    query: clean_query,
                    grep: clean_grep,
                    total_indexed: 0,
                    truncated: false,
                    source: "none".to_string(),
                    items: Vec::new(),
                    matches: Vec::new(),
                });
            };
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            if let Some(ref pattern) = clean_grep {
                let deny_home = !has_git_root && clean_prefix.is_none();
                let script = crate::core::workspace_files::build_remote_grep_script(
                    &root,
                    pattern,
                    regex,
                    clean_prefix.as_deref(),
                    eff_limit,
                    deny_home,
                );
                let out = self
                    .exec_remote_script(&script, Duration::from_secs(6))
                    .await
                    .map_err(|e| {
                        self.circuit
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .record_failure(id::now_ms(), e.to_string());
                        ApiError::new(
                            ErrorCode::Unavailable,
                            format!("bridge {} session_files grep failed: {e}", self.host_id),
                        )
                    })?
                    .into_utf8_lossy();
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_success();
                let (matches, truncated, is_none) =
                    crate::core::workspace_files::parse_remote_grep_output(&out.stdout, eff_limit)?;
                return Ok(SessionFilesResponse {
                    session_id: sid,
                    host_id,
                    is_remote: true,
                    root: if is_none { None } else { Some(root) },
                    query: String::new(),
                    grep: Some(pattern.clone()),
                    total_indexed: matches.len(),
                    truncated,
                    source: if is_none {
                        "none".to_string()
                    } else {
                        "remote_grep".to_string()
                    },
                    items: Vec::new(),
                    matches,
                });
            }

            let script = crate::core::workspace_files::build_remote_files_script_with_prefix(
                &root,
                clean_prefix.as_deref(),
                crate::core::workspace_files::MAX_INDEXED_PATHS,
            );
            let out = self
                .exec_remote_script(&script, Duration::from_secs(6))
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge {} session_files failed: {e}", self.host_id),
                    )
                })?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();
            let capped = &out.stdout[..out.stdout.len().min(2 * 1024 * 1024)];
            let text = String::from_utf8_lossy(capped);
            let ws = crate::core::workspace_files::parse_remote_files_output(
                &text,
                crate::core::workspace_files::MAX_INDEXED_PATHS,
            );
            let items = crate::core::workspace_files::rank_workspace_files(
                &ws.entries,
                &clean_query,
                eff_limit,
            );
            Ok(SessionFilesResponse {
                session_id: sid,
                host_id,
                is_remote: true,
                root: Some(root),
                query: clean_query,
                grep: None,
                total_indexed: ws.entries.len(),
                truncated: ws.truncated,
                source: ws.source,
                items,
                matches: Vec::new(),
            })
        })
    }

    fn read_session_file<'a>(
        &'a self,
        session: &'a SessionRecord,
        path: &'a str,
        line_start: Option<usize>,
        line_end: Option<usize>,
        max_bytes: usize,
    ) -> BoxFuture<'a, Result<SessionFileReadResponse, ApiError>> {
        let sid = session.session_id.clone();
        let host_id = self.host_id.0.clone();
        let roots = resolve_remote_session_roots(session);
        let path_owned = path.to_string();
        Box::pin(async move {
            let inner_script = build_remote_session_file_read_script(
                &roots,
                &path_owned,
                line_start,
                line_end,
                max_bytes,
            )?;
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            let script = format!(
                r#"OUT_TMP=$(mktemp "${{TMPDIR:-/tmp}}/sf-sf-out.XXXXXX") || exit 10
{{
{inner_script}
}} > "$OUT_TMP"
printf '__SF_RF_B64_BEGIN__\n'
base64 < "$OUT_TMP" 2>/dev/null || openssl base64 -e < "$OUT_TMP"
rm -f "$OUT_TMP" 2>/dev/null || true
printf '\n__SF_RF_B64_END__\n'
"#,
                inner_script = inner_script
            );

            let out = self
                .exec_remote_script(&script, Duration::from_secs(6))
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge {} read_session_file failed: {e}", self.host_id),
                    )
                })?
                .into_utf8_lossy();
            if !out.success {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "bridge {} read_session_file failed (exit {:?}): {}",
                        self.host_id,
                        out.code,
                        out.stderr.trim()
                    ),
                ));
            }
            let Some((_, after_begin)) = out.stdout.split_once("__SF_RF_B64_BEGIN__") else {
                return Err(ApiError::internal(
                    "bridge read_session_file missing begin marker",
                ));
            };
            let Some((b64_body, _)) = after_begin.split_once("__SF_RF_B64_END__") else {
                return Err(ApiError::internal(
                    "bridge read_session_file missing end marker",
                ));
            };
            let raw_stdout = decode_base64(b64_body).map_err(|e| {
                ApiError::internal(format!("bridge read_session_file base64 decode: {e}"))
            })?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            parse_remote_session_file_read_output(
                &raw_stdout,
                &out.stderr,
                sid,
                host_id,
                &path_owned,
            )
        })
    }

    fn session_git_diff<'a>(
        &'a self,
        session: &'a SessionRecord,
        file: Option<&'a str>,
        context: usize,
        stat_only: bool,
        exclude_secrets: bool,
    ) -> BoxFuture<'a, Result<SessionGitDiffResponse, ApiError>> {
        let sid = session.session_id.clone();
        let host_id = self.host_id.0.clone();
        let workdir_opt = resolve_remote_session_roots(session).into_iter().next();
        let file_owned = file.map(str::to_string);
        Box::pin(async move {
            let Some(workdir) = workdir_opt else {
                return Ok(crate::core::git_diff::not_git_repo_response(
                    sid.as_str(),
                    &host_id,
                ));
            };
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                cb.fast_fail_if_offline(&self.host_id, id::now_ms())?;
            }
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            let script = crate::core::git_diff::build_remote_git_diff_script(
                &workdir,
                file_owned.as_deref(),
                context,
                stat_only,
                exclude_secrets,
            );
            let out = self
                .exec_remote_script(&script, crate::core::git_diff::REMOTE_GIT_TIMEOUT)
                .await
                .map_err(|e| {
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), e.to_string());
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!("bridge {} git-diff failed: {e}", self.host_id),
                    )
                })?;
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            let stdout_owned = out.stdout;
            let sid_owned = sid.as_str().to_string();
            let hid_owned = host_id;
            tokio::task::spawn_blocking(move || {
                let snap_opt = crate::core::git_diff::parse_remote_git_diff_output(
                    &stdout_owned,
                    stat_only,
                    exclude_secrets,
                )?;
                let Some(snap) = snap_opt else {
                    return Ok(crate::core::git_diff::not_git_repo_response(
                        &sid_owned, &hid_owned,
                    ));
                };
                Ok(crate::core::git_diff::assemble_git_diff_response(
                    sid_owned, hid_owned, snap, stat_only,
                ))
            })
            .await
            .map_err(|e| ApiError::internal(format!("bridge git-diff join: {e}")))?
        })
    }

    fn fetch_quota<'a>(
        &'a self,
        agent: AgentKind,
    ) -> BoxFuture<'a, Result<crate::core::quota::AgentQuotaReport, ApiError>> {
        Box::pin(async move {
            use crate::core::quota::{error_report, not_implemented_report};

            let host = self.host_id.as_str();
            let raw_bin = self.agent_bin(agent).trim().to_string();
            let Some((script, timeout, bin_label)) = build_remote_quota_script(agent, &raw_bin)
            else {
                return Ok(not_implemented_report(agent, host));
            };
            let err_source = remote_quota_err_source("bridge", agent);
            {
                let cb = self.circuit.lock().unwrap_or_else(|p| p.into_inner());
                if let Err(err) = cb.fast_fail_if_offline(&self.host_id, id::now_ms()) {
                    return Ok(error_report(agent, host, &err_source, err.message, None));
                }
            }

            let started = Instant::now();
            let _permit = self
                .io_sem
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ApiError::internal("bridge io semaphore closed"))?;

            let raw_res = self.exec_remote_script(&script, timeout).await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let out = match raw_res {
                Ok(o) => o.into_utf8_lossy(),
                Err(e) => {
                    let msg = format!("bridge {host} {} 额度查询失败：{e}", agent.as_str());
                    self.circuit
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_failure(id::now_ms(), msg.clone());
                    return Ok(error_report(
                        agent,
                        host,
                        &err_source,
                        msg,
                        Some(elapsed_ms),
                    ));
                }
            };
            if out.code == Some(255) {
                let msg = format!(
                    "bridge {host} {} 额度查询连接中断（exit 255）：{}",
                    agent.as_str(),
                    out.stderr.trim()
                );
                self.circuit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_failure(id::now_ms(), msg.clone());
                return Ok(error_report(
                    agent,
                    host,
                    &err_source,
                    msg,
                    Some(elapsed_ms),
                ));
            }
            self.circuit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_success();

            Ok(parse_remote_quota_script_output(
                agent, &bin_label, host, "bridge", &out, elapsed_ms,
            )
            .await)
        })
    }
}

#[allow(dead_code)]
fn _assert_stat_used(_s: RemoteFileStat) {
    let _ = REMOTE_SF_STAT_FN;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NodeKindConfig;
    use std::os::unix::fs::PermissionsExt;

    fn make_temp_test_dir(prefix: &str) -> PathBuf {
        let seq = BRIDGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sf-bridge-test-{prefix}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_executable(path: &Path, content: &str) {
        fs::write(path, content).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn sha256_nist_vectors_and_base64_roundtrip() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let multi = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            sha256_hex(multi),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let binary: Vec<u8> = (0..=255u8).cycle().take(1027).collect();
        let encoded = encode_base64(&binary);
        let decoded = decode_base64(&encoded).unwrap();
        assert_eq!(decoded, binary);
    }

    #[tokio::test]
    async fn mock_bridge_discovery_exec_dispatch_and_base64_file_roundtrip() {
        let root = make_temp_test_dir("roundtrip");
        let remote_home = root.join("remote_home");
        let remote_proj = remote_home.join("work/demo");
        let mock_bin_dir = root.join("bin");
        let state_dir = root.join("state");
        fs::create_dir_all(&remote_proj).unwrap();
        fs::create_dir_all(&mock_bin_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        let dispatch_log = root.join("tmux_dispatch.log");

        // Fake `tmux` binary simulating a live Claude session in `%7` (`work/demo`)
        // and logging load-buffer / paste-buffer / send-keys invocations!
        let fake_tmux = mock_bin_dir.join("mock-tmux");
        let fake_tmux_script = format!(
            r#"#!/bin/sh
LOG="{log}"
BUF_FILE="{buf}"
PROJ="{proj}"
TAB=$(printf '\t')
case "$1" in
  list-panes)
    printf '%%7\tmain\t@1\t0\t0\t42420\tclaude\t%s\t1\t1\t1\t0\t0\t0\t0\t0\t1\tclaude\t\t12\t24\n' "$PROJ"
    ;;
  list-clients)
    exit 0
    ;;
  list-sessions)
    printf 'main\nwork\n'
    ;;
  display-message)
    for last; do :; done
    case "$last" in
      *"history_size"*) printf '12\t24\t0\t0\n' ;;
      *"cursor_y"*) printf '1\n' ;;
      *) printf 'main\tmain:0.0\n' ;;
    esac
    ;;
  capture-pane)
    case "$*" in
      *" -E "*) printf '> \n' ;;
      *) printf 'Claude Code v1.0\n> \n? for shortcuts\n' ;;
    esac
    ;;
  load-buffer)
    # load-buffer -b BUF FILE
    cp "$4" "$BUF_FILE"
    printf 'LOAD:%s\n' "$(cat "$4")" >> "$LOG"
    ;;
  paste-buffer)
    printf 'PASTE:%s\n' "$7" >> "$LOG"
    ;;
  send-keys)
    printf 'KEYS:%s:%s\n' "$3" "$4" >> "$LOG"
    ;;
  *)
    exit 0
    ;;
esac
"#,
            log = dispatch_log.display(),
            buf = root.join("last_buf.txt").display(),
            proj = remote_proj.display(),
        );
        write_executable(&fake_tmux, &fake_tmux_script);

        // Mock consumer remote-desktop bridge wrapper (`mock-todesk-bridge.sh`):
        // - Intentionally closes stdin (`exec </dev/null`) to simulate terminal relays that
        //   drop raw stdin!
        // - Overrides `HOME` to `remote_home` so staging/discovery stay isolated in temp dir.
        let bridge_wrapper = root.join("mock-todesk-bridge.sh");
        let wrapper_script = format!(
            r#"#!/bin/sh
exec </dev/null
export HOME="{home}"
export PATH="{bindir}:$PATH"
if [ "$1" = "--relay-cmd" ]; then
  shift
fi
exec /bin/sh -c "$1"
"#,
            home = remote_home.display(),
            bindir = mock_bin_dir.display(),
        );
        write_executable(&bridge_wrapper, &wrapper_script);

        let cfg = NodeConfig {
            id: "todesk-box".into(),
            display_name: Some("ToDesk 测试机".into()),
            kind: NodeKindConfig::Bridge,
            bridge_provider: "todesk".into(),
            exec_cmd: vec![
                bridge_wrapper.to_string_lossy().to_string(),
                "--relay-cmd".into(),
                "{cmd}".into(),
            ],
            tmux_bin: fake_tmux.to_string_lossy().to_string(),
            zellij_enabled: false,
            include_shell_panes: true,
            ..NodeConfig::default()
        };
        cfg.validate().unwrap();

        let provider = BridgeNodeProvider::new(&cfg, &state_dir);

        // 1. RTT probe & tmux list-sessions over BridgeExec
        let sessions = provider.list_tmux_sessions().await.unwrap();
        assert_eq!(sessions, vec!["main".to_string(), "work".to_string()]);

        // 2. Full compound session discovery (`sync_with_claimed`)
        let snap = provider
            .sync_with_claimed("ToDesk 测试机", &HashSet::new())
            .await
            .expect("bridge discovery should succeed");
        assert_eq!(snap.host.status, HostStatus::Online);
        assert_eq!(snap.host.active_endpoint.as_deref(), Some("bridge:todesk"));
        assert!(snap.rtt_ms_present_or_valid());
        assert!(
            snap.sessions
                .iter()
                .any(
                    |s| s.pane.as_ref().map(|p| p.as_str()) == Some("todesk-box:%7")
                        && s.agent == AgentKind::Claude
                ),
            "expected discovered Claude session on todesk-box:%7, got: {:?}",
            snap.sessions
        );

        // 3. 7-point gate check + interactive prompt dispatch with tricky shell metacharacters!
        let gate = provider
            .verify_seven_point_gate(
                &PaneId::new("%7"),
                SessionState::Idle,
                &GateConfig::default(),
            )
            .await
            .unwrap();
        assert!(gate.passed, "7-point gate should pass: {gate:?}");

        let tricky_prompt = "Fix bug in '$HOME' && echo \"safe\"; `uname` 中文测试";
        let report = provider
            .dispatch_interactive(None, &PaneId::new("%7"), tricky_prompt, 0)
            .await
            .unwrap();
        assert_eq!(report.status, DeliveryStatus::Delivered);
        let logged = fs::read_to_string(&dispatch_log).unwrap();
        assert!(logged.contains(&format!("LOAD:{tricky_prompt}")));
        assert!(logged.contains("PASTE:%7"));
        assert!(logged.contains("KEYS:%7:C-m"));

        // 4. Base64-over-exec_cmd staging & fetching roundtrip (both small & multi-chunk > 36 KiB binary!)
        let src_small = root.join("local_small.bin");
        let small_bytes: Vec<u8> = b"\x00\xff\xfehello-bridge-\xe4\xb8\xad\xe6\x96\x87\n".to_vec();
        fs::write(&src_small, &small_bytes).unwrap();

        let src_large = root.join("local_large.bin");
        let large_bytes: Vec<u8> = (0..90_000usize)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xff) as u8)
            .collect();
        fs::write(&src_large, &large_bytes).unwrap();

        let staged_map = provider
            .stage_input_files(&[
                ("small.bin".to_string(), src_small.clone()),
                ("large.bin".to_string(), src_large.clone()),
            ])
            .await
            .expect("base64 staging should succeed without stdin");

        let remote_small = staged_map.get(&src_small).unwrap();
        let remote_large = staged_map.get(&src_large).unwrap();

        let pulled_small = provider
            .fetch_remote_file_verified(remote_small, 1024 * 1024)
            .await
            .expect("base64 fetch small should succeed");
        assert_eq!(pulled_small, small_bytes);

        let pulled_large = provider
            .fetch_remote_file_verified(remote_large, 1024 * 1024)
            .await
            .expect("base64 fetch large should succeed");
        assert_eq!(pulled_large, large_bytes);

        // Enforce size cap on pull
        let too_small_cap = provider
            .fetch_remote_file_verified(remote_large, 1024)
            .await;
        assert!(
            too_small_cap.is_err(),
            "pull exceeding cap must be rejected"
        );

        // 5. Remote file preview (`read_remote_file`) + path-traversal gate check
        let preview_file = remote_proj.join("README.md");
        fs::write(&preview_file, "# Hello Bridge File Preview\nLine 2\n").unwrap();
        let read_ok = provider
            .read_remote_file(
                &preview_file.to_string_lossy(),
                &[remote_proj.to_string_lossy().to_string()],
                0,
                4096,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&read_ok.data),
            "# Hello Bridge File Preview\nLine 2\n"
        );

        let blocked = provider
            .read_remote_file("/etc/hosts", &[], 0, 1024, false)
            .await;
        assert!(
            blocked.is_err(),
            "path outside remote HOME/workspace must be rejected"
        );

        // 6. Explicit push_cmd / pull_cmd templates with SHA-256 verification
        let push_helper = root.join("mock-push.sh");
        write_executable(&push_helper, "#!/bin/sh\ncp \"$1\" \"$2\"\n");
        let pull_helper = root.join("mock-pull.sh");
        write_executable(&pull_helper, "#!/bin/sh\ncp \"$1\" \"$2\"\n");

        let cfg_custom_xfer = NodeConfig {
            id: "sunlogin-box".into(),
            kind: NodeKindConfig::Bridge,
            bridge_provider: "sunlogin".into(),
            exec_cmd: vec![bridge_wrapper.to_string_lossy().to_string(), "{cmd}".into()],
            push_cmd: vec![
                push_helper.to_string_lossy().to_string(),
                "{src}".into(),
                "{dst}".into(),
            ],
            pull_cmd: vec![
                pull_helper.to_string_lossy().to_string(),
                "{src}".into(),
                "{dst}".into(),
            ],
            tmux_bin: fake_tmux.to_string_lossy().to_string(),
            zellij_enabled: false,
            ..NodeConfig::default()
        };
        cfg_custom_xfer.validate().unwrap();
        let prov_xfer = BridgeNodeProvider::new(&cfg_custom_xfer, &state_dir);
        let staged_xfer = prov_xfer
            .stage_input_files(&[("via_push.bin".to_string(), src_small.clone())])
            .await
            .expect("push_cmd staging with SHA-256 check should succeed");
        let pulled_xfer = prov_xfer
            .fetch_remote_file_verified(staged_xfer.get(&src_small).unwrap(), 65536)
            .await
            .expect("pull_cmd fetch with SHA-256 check should succeed");
        assert_eq!(pulled_xfer, small_bytes);

        // 7. `fetch_quota` over zero-stdin BridgeExec (Dsh unconfigured + Claude not_implemented)
        let dsh_quota = provider.fetch_quota(AgentKind::Dsh).await.unwrap();
        assert_eq!(
            dsh_quota.status,
            crate::core::quota::QuotaStatus::NotConfigured,
            "expected NotConfigured DSH quota report on clean mock home, got: {dsh_quota:?}"
        );
        assert_eq!(dsh_quota.source, "bridge_dsh_account");
        let claude_quota = provider.fetch_quota(AgentKind::Claude).await.unwrap();
        assert_eq!(
            claude_quota.status,
            crate::core::quota::QuotaStatus::NotImplemented
        );

        let _ = fs::remove_dir_all(&root);
    }

    trait SnapRttExt {
        fn rtt_ms_present_or_valid(&self) -> bool;
    }
    impl SnapRttExt for NodeSnapshot {
        fn rtt_ms_present_or_valid(&self) -> bool {
            self.host.rtt_ms.is_some()
        }
    }
}
