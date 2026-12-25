//! Human CLI (contracts §8). Exit codes: 0 ok, 1 error, 2 usage,
//! 3 daemon unavailable, 4 gate rejected.

use clap::{Args, Parser, Subcommand};
use starfane_daemon::client::{ClientError, DaemonClient};
use starfane_daemon::{DaemonConfig, StarfaneConfig};
use starfane_proto::*;
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const EXIT_ERR: i32 = 1;
const EXIT_UNAVAILABLE: i32 = 3;
const EXIT_GATE: i32 = 4;

#[derive(Debug, Parser)]
#[command(
    name = "starfane",
    version,
    about = "Interactive multi-agent coordinator for tmux (claude / codex / agy / dsh)"
)]
struct Cli {
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    /// Daemon socket (default: $STARFANE_SOCKET or ~/.local/state/starfane/starfaned.sock).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Hook hot path (handled before clap; listed for --help only).
    Emit {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        event: Option<String>,
    },
    /// Run the control-plane daemon.
    Daemon(DaemonArgs),
    /// Install, restart, uninstall, or inspect OS auto-start daemon service (launchd / systemd).
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Read-only environment / hook / trust checks.
    Doctor,
    /// Install starfane hooks + MCP registration (dry-run first, backups always).
    Install(InstallArgs),
    /// Remove only starfane-marked hook entries and the MCP registration.
    Uninstall(InstallArgs),
    /// List sessions and pipelines.
    Ls {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        project: Option<String>,
    },
    /// stdio MCP server (launched by the agent).
    Mcp {
        #[arg(long)]
        agent: String,
    },
    /// Hand off context from one session to another.
    Handoff(HandoffArgs),
    /// Feature / generic pipelines.
    Pipeline {
        #[command(subcommand)]
        cmd: PipelineCmd,
    },
    /// Two-speed debug: `starfane debug "<symptom; bindings>"`, `starfane debug continue|stop <id>`.
    Debug(DebugArgs),
    /// review.v1 records, feedback and precision.
    Review {
        #[command(subcommand)]
        cmd: ReviewCmd,
    },
    /// Open the Web console.
    Web {
        #[arg(long)]
        print_url: bool,
        #[arg(long)]
        no_open: bool,
    },
    /// Backup and restore tmux sessions, windows, split layouts, and agent sessions.
    Tmux {
        #[command(subcommand)]
        cmd: TmuxCmd,
    },
    /// Migrate a live or suspended session to another host (Native state rewrite or Handoff).
    Migrate(MigrateArgs),
    /// Run an interactive DeepSeek Harness (`dsh`) ACP bridge session inside tmux.
    DshSession(crate::dsh_session::DshSessionArgs),
}

#[derive(Debug, Args)]
struct MigrateArgs {
    /// Source session selector (%pane, s:<id>, <session_id>, or unique agent name).
    session: String,
    /// Target host id (e.g. local, gpu, peer-1).
    #[arg(long)]
    to: String,
    /// Target working directory (defaults to mirrored path on target host).
    #[arg(long)]
    dir: Option<String>,
    /// Migration mode: native | handoff.
    #[arg(long, value_parser = ["native", "handoff"])]
    mode: Option<String>,
    /// Workspace sync mode: rsync | none.
    #[arg(long, value_parser = ["rsync", "none"])]
    sync: Option<String>,
    /// Keep the source session running instead of suspending it before handoff.
    #[arg(long)]
    no_suspend: bool,
    /// Target tmux session name.
    #[arg(long)]
    tmux_session: Option<String>,
    /// Target tmux window name.
    #[arg(long)]
    name: Option<String>,
    /// Run preflight checks only without modifying source or target.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Subcommand)]
enum ServiceCmd {
    /// Install and start the OS auto-start service (`launchd` on macOS / `systemd --user` on Linux).
    Install,
    /// Restart the installed OS auto-start service without rewriting its unit/plist.
    Restart,
    /// Stop and remove the OS auto-start service.
    Uninstall,
    /// Inspect OS auto-start service registration and daemon health.
    Status,
}

#[derive(Debug, Subcommand)]
enum TmuxCmd {
    /// Capture a tmux/Zellij layout snapshot (uses live daemon state if running, else inspects local tmux/Zellij).
    Backup {
        /// Target host ID (`local` or remote host ID; uses daemon when running).
        #[arg(long)]
        host: Option<String>,
        /// Capture snapshots across all configured online hosts via running daemon.
        #[arg(long, conflicts_with = "host")]
        all_hosts: bool,
        /// Write a snapshot even when layout/sessions match the latest saved snapshot.
        #[arg(long)]
        force: bool,
    },
    /// Restore tmux/Zellij sessions from the latest (or specified) snapshot without touching existing sessions.
    Restore {
        /// Target host ID (`local` or remote host ID; requires running daemon for remote hosts).
        #[arg(long)]
        host: Option<String>,
        /// Snapshot filename or path (defaults to latest.json).
        #[arg(long)]
        file: Option<PathBuf>,
        /// Agent launch mode on restore: preserve | suspended | active.
        #[arg(long, value_parser = ["preserve", "suspended", "active"])]
        mode: Option<String>,
        /// Recreate sessions/windows/panes without re-launching `claude` / `codex` / `agy` resume commands.
        #[arg(long)]
        no_agents: bool,
        /// Show what would be restored without creating any tmux sessions.
        #[arg(long)]
        dry_run: bool,
    },
    /// List saved tmux/Zellij layout snapshots (or inspect multi-host status with `--all-hosts`).
    Backups {
        /// Target host ID (`local` or remote host ID).
        #[arg(long)]
        host: Option<String>,
        /// Show latest backup readiness across all hosts via running daemon.
        #[arg(long, conflicts_with = "host")]
        all_hosts: bool,
    },
}

#[derive(Debug, Args)]
struct DaemonArgs {
    /// Fork to background (log to <state>/starfaned.log).
    #[arg(long)]
    detach: bool,
    /// Stay in the foreground (default).
    #[arg(long)]
    foreground: bool,
    /// Stop any running daemon cleanly and start a fresh instance.
    #[arg(long)]
    restart: bool,
    /// Serve web assets from this directory (dev hot reload).
    #[arg(long)]
    web_dir: Option<PathBuf>,
    #[arg(long)]
    port: Option<u16>,
    /// Web console UI display language (`zh` or `en`).
    #[arg(long)]
    lang: Option<String>,
}

#[derive(Debug, Args)]
struct InstallArgs {
    #[arg(long = "agent")]
    agents: Vec<String>,
    #[arg(long)]
    all: bool,
    /// user | project
    #[arg(long, default_value = "user")]
    scope: String,
    #[arg(long)]
    dry_run: bool,
    /// agy: also hook side-effecting PreToolUse/PostToolUse (permission heuristic).
    #[arg(long)]
    agy_permission_heuristic: bool,
    #[arg(long)]
    no_mcp: bool,
}

#[derive(Debug, Args)]
struct HandoffArgs {
    #[arg(long)]
    from: String,
    #[arg(long)]
    to: String,
    #[arg(long, default_value = "review")]
    intent: String,
    #[arg(long, default_value = "read_only")]
    mode: String,
    #[arg(short = 'm', long)]
    summary: Option<String>,
    #[arg(long)]
    body_file: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum PipelineCmd {
    New {
        utterance: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        playbook: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    List {
        #[arg(long)]
        all: bool,
    },
    Show {
        id: String,
    },
    Confirm {
        id: String,
    },
    Approve {
        id: String,
    },
    Reject {
        id: String,
        #[arg(short = 'm', long)]
        message: Option<String>,
    },
    Cancel {
        id: String,
    },
}

#[derive(Debug, Args)]
struct DebugArgs {
    /// `"<symptom; bindings>"` or `continue <id>` / `stop <id>`.
    #[arg(required = true, num_args = 1..)]
    words: Vec<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    yes: bool,
}

#[derive(Debug, Subcommand)]
enum ReviewCmd {
    Show {
        id: String,
    },
    Feedback {
        review: String,
        finding: String,
        /// valid | false-positive | wontfix
        label: String,
        #[arg(short = 'm', long)]
        message: Option<String>,
    },
    Verdict {
        review: String,
        finding: String,
        /// confirmed | needs_human | downgraded | disproved
        verdict: String,
        #[arg(long)]
        to: Option<String>,
        #[arg(short = 'm', long)]
        message: Option<String>,
    },
    Precision {
        #[arg(long)]
        agent: Option<String>,
    },
}

struct Ctx {
    json: bool,
    socket: PathBuf,
}

#[derive(Debug)]
struct CliError {
    code: i32,
    msg: String,
}

impl From<ClientError> for CliError {
    fn from(e: ClientError) -> Self {
        let code = match &e {
            ClientError::Unavailable(_) => EXIT_UNAVAILABLE,
            ClientError::Api(a) if a.code == ErrorCode::GateRejected => EXIT_GATE,
            _ => EXIT_ERR,
        };
        CliError {
            code,
            msg: e.to_string(),
        }
    }
}

fn err(msg: impl Into<String>) -> CliError {
    CliError {
        code: EXIT_ERR,
        msg: msg.into(),
    }
}

type R<T> = Result<T, CliError>;

pub fn run() -> i32 {
    let cli = Cli::parse();
    let ctx = Ctx {
        json: cli.json,
        socket: cli.socket.clone().unwrap_or_else(paths::socket_path),
    };
    let result = match cli.command {
        Cmd::Emit { .. } => Ok(()), // unreachable: handled in main before clap
        Cmd::Daemon(a) => daemon(&ctx, a),
        Cmd::Service { cmd } => {
            let action = match cmd {
                ServiceCmd::Install => crate::service::ServiceAction::Install,
                ServiceCmd::Restart => crate::service::ServiceAction::Restart,
                ServiceCmd::Uninstall => crate::service::ServiceAction::Uninstall,
                ServiceCmd::Status => crate::service::ServiceAction::Status,
            };
            return crate::service::run_service(action, ctx.json);
        }
        Cmd::Doctor => doctor(&ctx),
        Cmd::Install(a) => install(&ctx, a, false),
        Cmd::Uninstall(a) => install(&ctx, a, true),
        Cmd::Ls { all, project } => ls(&ctx, all, project),
        Cmd::Mcp { agent } => {
            let agent = match AgentKind::parse_coding_agent(&agent) {
                Some(a) => a,
                None => return usage(&format!("unknown agent {agent}")),
            };
            return starfane_daemon::mcp::run_stdio(agent, &ctx.socket);
        }
        Cmd::Handoff(a) => handoff(&ctx, a),
        Cmd::Pipeline { cmd } => pipeline(&ctx, cmd),
        Cmd::Debug(a) => debug(&ctx, a),
        Cmd::Review { cmd } => review(&ctx, cmd),
        Cmd::Web { print_url, no_open } => web(&ctx, print_url, no_open),
        Cmd::Tmux { cmd } => tmux_cmd(&ctx, cmd),
        Cmd::Migrate(a) => migrate(&ctx, a),
        Cmd::DshSession(a) => return crate::dsh_session::run_dsh_session(a),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("starfane: {}", e.msg);
            e.code
        }
    }
}

fn usage(msg: &str) -> i32 {
    eprintln!("starfane: {msg}");
    2
}

fn client(ctx: &Ctx) -> R<DaemonClient> {
    Ok(DaemonClient::connect(&ctx.socket, true)?)
}

fn print_json(v: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
    );
}

fn load_config() -> R<StarfaneConfig> {
    StarfaneConfig::load(&paths::config_path()).map_err(err)
}

fn cwd_root() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn project_root(arg: Option<String>) -> R<String> {
    match arg {
        Some(p) => {
            let path = Path::new(&p);
            if path.is_dir() {
                std::fs::canonicalize(path)
                    .map(|c| c.to_string_lossy().into_owned())
                    .map_err(|e| err(format!("{p}: {e}")))
            } else {
                Ok(p) // a project name; the daemon resolves it
            }
        }
        None => cwd_root().ok_or_else(|| err("not inside a git repository; pass --project")),
    }
}

fn confirm_prompt(question: &str) -> bool {
    print!("{question} [y/N] ");
    let _flush_best_effort = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

// ---------------------------------------------------------------------------
// daemon / doctor / install
// ---------------------------------------------------------------------------

fn read_daemon_pid(pid_path: &Path) -> Option<i32> {
    let raw = std::fs::read_to_string(pid_path).ok()?;
    let pid: i32 = raw.trim().parse().ok()?;
    (pid > 0).then_some(pid)
}

#[cfg(unix)]
fn unix_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: `kill(pid, 0)` only queries process existence for `pid > 0`.
    unsafe { kill(pid, 0) == 0 }
}

#[cfg(unix)]
fn unix_send_sigterm(pid: i32) {
    if pid <= 0 {
        return;
    }
    const SIGTERM: std::ffi::c_int = 15;
    extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: POSIX `kill(pid, SIGTERM)` on validated positive PID.
    unsafe {
        let _ = kill(pid, SIGTERM);
    }
}

fn stop_running_daemon(ctx: &Ctx) -> R<()> {
    let pid_path = paths::state_dir().join("starfaned.pid");
    let pid = read_daemon_pid(&pid_path);
    let sock_live = std::os::unix::net::UnixStream::connect(&ctx.socket).is_ok();
    #[cfg(unix)]
    let proc_live = pid.is_some_and(unix_pid_alive);
    #[cfg(not(unix))]
    let proc_live = false;

    if !sock_live && !proc_live {
        return Ok(());
    }

    if sock_live {
        if let Ok(mut c) = DaemonClient::connect(&ctx.socket, false) {
            let _ = c.call(DaemonCommand::Shutdown);
        }
    }
    #[cfg(unix)]
    if let Some(p) = pid.filter(|&p| unix_pid_alive(p)) {
        unix_send_sigterm(p);
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let s_up = std::os::unix::net::UnixStream::connect(&ctx.socket).is_ok();
        #[cfg(unix)]
        let p_up = pid.is_some_and(unix_pid_alive);
        #[cfg(not(unix))]
        let p_up = false;
        if !s_up && !p_up {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err(err("timed out waiting for running daemon to stop"))
}

fn daemon(ctx: &Ctx, a: DaemonArgs) -> R<()> {
    if a.restart && !a.foreground {
        stop_running_daemon(ctx)?;
    }
    if a.detach && !a.foreground {
        let state = paths::state_dir();
        std::fs::create_dir_all(&state).map_err(|e| err(format!("{}: {e}", state.display())))?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths::log_path())
            .map_err(|e| err(format!("open log: {e}")))?;
        let log2 = log.try_clone().map_err(|e| err(e.to_string()))?;
        let exe = std::env::current_exe().map_err(|e| err(e.to_string()))?;
        let mut cmd = Command::new(exe);
        cmd.arg("daemon").arg("--foreground");
        if let Some(d) = &a.web_dir {
            cmd.arg("--web-dir").arg(d);
        }
        if let Some(p) = a.port {
            cmd.arg("--port").arg(p.to_string());
        }
        if let Some(l) = &a.lang {
            cmd.arg("--lang").arg(l);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(log)
            .stderr(log2);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            extern "C" {
                fn setsid() -> std::ffi::c_int;
            }
            // Start a fresh POSIX session detached from the caller's controlling TTY so closing
            // the launching shell never sends SIGHUP to `starfaned` or its child processes (e.g. `lark-cli`).
            // SAFETY: `setsid()` is async-signal-safe per POSIX.1-2008.
            unsafe {
                cmd.pre_exec(|| {
                    if setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        cmd.spawn().map_err(|e| err(format!("spawn daemon: {e}")))?;
        if a.restart {
            let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < ready_deadline {
                if std::os::unix::net::UnixStream::connect(&ctx.socket).is_ok() {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            return Err(err("restarted daemon did not become ready in time"));
        }
        return Ok(());
    }
    crate::logger::init();
    let mut config = load_config()?;
    if let Some(p) = a.port {
        config.web.port = p;
    }
    if let Some(l) = a.lang {
        config.web.lang = l;
        config.web.validate().map_err(err)?;
    }
    let cfg = DaemonConfig {
        state_dir: paths::state_dir(),
        socket: paths::socket_path(),
        config,
        web_dir: a.web_dir,
        foreground: true,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| err(format!("tokio runtime: {e}")))?;
    let res = rt
        .block_on(starfane_daemon::run_with_config_path(
            cfg,
            paths::config_path(),
        ))
        .map_err(|e| match e {
            starfane_daemon::DaemonError::AlreadyRunning(m) => CliError {
                code: EXIT_ERR,
                msg: format!("daemon already running at {m}"),
            },
            other => err(other.to_string()),
        });
    // Bound Tokio shutdown instead of `Runtime::drop`'s unbounded wait so an in-flight
    // offline SSH `spawn_blocking` probe (`ConnectTimeout=5`) never stalls daemon restarts
    // after durable state, backup, and socket cleanup have already completed.
    rt.shutdown_timeout(std::time::Duration::from_millis(120));
    res
}

fn home() -> R<PathBuf> {
    std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| err("$HOME is not set"))
}

fn starfane_bin() -> R<PathBuf> {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| err(format!("cannot resolve starfane binary: {e}")))
}

fn doctor(ctx: &Ctx) -> R<()> {
    let env = starfane_adapters::DoctorEnv {
        home: home()?,
        path_var: std::env::var("PATH").unwrap_or_default(),
        starfane_bin: starfane_bin()?,
    };
    let mut findings = starfane_adapters::doctor_checks(&env);
    #[cfg(target_os = "macos")]
    findings.push(crate::service::doctor_macos_codesign(
        &env.home,
        &env.starfane_bin,
    ));
    let reachable = DaemonClient::connect(&ctx.socket, false)
        .and_then(|mut c| c.call(DaemonCommand::Ping))
        .is_ok();
    findings.push(starfane_adapters::DoctorFinding {
        id: "daemon".into(),
        agent: None,
        level: if reachable {
            starfane_adapters::Level::Ok
        } else {
            starfane_adapters::Level::Warn
        },
        message: if reachable {
            format!("daemon reachable at {}", ctx.socket.display())
        } else {
            format!(
                "daemon not running at {} (it starts on the first hook)",
                ctx.socket.display()
            )
        },
        fix_hint: (!reachable).then(|| "starfane daemon --detach".to_string()),
    });
    match load_config() {
        Ok(c) => {
            findings.push(starfane_adapters::DoctorFinding {
                id: "config".into(),
                agent: None,
                level: starfane_adapters::Level::Ok,
                message: format!(
                    "config {} (web {}:{}, easytier {}, tailscale {}, feishu {}, shell_panes {})",
                    paths::config_path().display(),
                    c.web.bind,
                    c.web.port,
                    if c.web.allow_easytier { "on" } else { "off" },
                    if c.web.allow_tailscale { "on" } else { "off" },
                    if c.feishu.enabled { "on" } else { "off" },
                    if c.discovery.include_shell_panes {
                        "on"
                    } else {
                        "off"
                    }
                ),
                fix_hint: None,
            });
            let backups = {
                let db_path = paths::state_dir().join(starfane_daemon::db::DB_FILE_NAME);
                let db_list = if db_path.is_file() {
                    starfane_daemon::store::Store::new(paths::state_dir())
                        .list_tmux_snapshots("local")
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                if !db_list.is_empty() {
                    db_list
                } else {
                    starfane_tmux::list_snapshots(&paths::tmux_backups_dir()).unwrap_or_default()
                }
            };
            findings.push(starfane_adapters::DoctorFinding {
                id: "tmux.backup".into(),
                agent: None,
                level: starfane_adapters::Level::Ok,
                message: format!(
                    "tmux.backup {} (interval {}s, auto_restore {}, snapshots {})",
                    if c.tmux.backup.enabled { "on" } else { "off" },
                    c.tmux.backup.interval_secs,
                    if c.tmux.backup.auto_restore_on_start {
                        "on"
                    } else {
                        "off"
                    },
                    backups.len()
                ),
                fix_hint: (!c.tmux.backup.enabled).then(|| {
                    "enable `[tmux.backup] enabled = true` in config.toml if desired".into()
                }),
            });
        }
        Err(e) => findings.push(starfane_adapters::DoctorFinding {
            id: "config".into(),
            agent: None,
            level: starfane_adapters::Level::Error,
            message: e.msg,
            fix_hint: Some("fix the TOML syntax".into()),
        }),
    }
    if ctx.json {
        print_json(&serde_json::to_value(&findings).unwrap_or_default());
    } else {
        for f in &findings {
            let mark = match f.level {
                starfane_adapters::Level::Ok => "✓",
                starfane_adapters::Level::Warn => "!",
                starfane_adapters::Level::Error => "✗",
            };
            let agent = f.agent.map(|a| format!("[{a}] ")).unwrap_or_default();
            println!("{mark} {agent}{}", f.message);
            if let Some(h) = &f.fix_hint {
                println!("    → {h}");
            }
        }
    }
    if findings
        .iter()
        .any(|f| f.level == starfane_adapters::Level::Error)
    {
        return Err(err("doctor found errors"));
    }
    Ok(())
}

fn line_diff(before: &str, after: &str) -> String {
    let b: Vec<&str> = before.lines().collect();
    let a: Vec<&str> = after.lines().collect();
    let mut out = String::new();
    for l in &b {
        if !a.contains(l) {
            out.push_str(&format!("-{l}\n"));
        }
    }
    for l in &a {
        if !b.contains(l) {
            out.push_str(&format!("+{l}\n"));
        }
    }
    out
}

fn install(ctx: &Ctx, a: InstallArgs, uninstall: bool) -> R<()> {
    let agents: Vec<AgentKind> = if a.all || a.agents.is_empty() {
        AgentKind::ALL.to_vec()
    } else {
        a.agents
            .iter()
            .map(|s| {
                AgentKind::parse_coding_agent(s).ok_or_else(|| err(format!("unknown agent {s}")))
            })
            .collect::<R<_>>()?
    };
    let scope = match a.scope.as_str() {
        "user" => starfane_adapters::Scope::User,
        "project" => starfane_adapters::Scope::Project(PathBuf::from(
            cwd_root().ok_or_else(|| err("--scope project needs a git repository"))?,
        )),
        other => return Err(err(format!("unknown scope {other} (user|project)"))),
    };
    let home = home()?;
    let bin = starfane_bin()?;
    let mut summary = Vec::new();
    for agent in agents {
        let plan = if uninstall {
            starfane_adapters::uninstall_plan(agent, &home, &scope, &bin)
        } else {
            starfane_adapters::install_plan(
                agent,
                &home,
                &starfane_adapters::InstallOptions {
                    scope: scope.clone(),
                    dry_run: a.dry_run,
                    starfane_bin: bin.clone(),
                    agy_permission_heuristic: a.agy_permission_heuristic,
                    register_mcp: !a.no_mcp,
                },
            )
        }
        .map_err(|e| err(format!("{agent}: {e}")))?;
        if !ctx.json {
            println!("== {agent} ==");
            for fc in &plan.file_changes {
                println!("--- {}", fc.path.display());
                print!(
                    "{}",
                    line_diff(
                        fc.before.as_deref().unwrap_or(""),
                        fc.after.as_deref().unwrap_or("")
                    )
                );
            }
            for c in &plan.commands {
                println!("$ {}", c.join(" "));
            }
            for n in &plan.notes {
                println!("note: {n}");
            }
        }
        let backup = if a.dry_run {
            None
        } else {
            Some(
                starfane_adapters::apply_plan(&plan, &paths::backups_dir())
                    .map_err(|e| err(format!("{agent}: {e}")))?,
            )
        };
        summary.push(serde_json::json!({"agent": agent, "plan": plan, "backup": backup}));
    }
    if ctx.json {
        print_json(&serde_json::Value::Array(summary));
    } else if a.dry_run {
        println!("(dry run — nothing written)");
    } else {
        println!("done; backups under {}", paths::backups_dir().display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ls / handoff
// ---------------------------------------------------------------------------

fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}K", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

fn ls(ctx: &Ctx, all: bool, project: Option<String>) -> R<()> {
    let mut c = client(ctx)?;
    let sessions: Vec<SessionRecord> = c.call_as(DaemonCommand::ListSessions {
        project: project.clone(),
        host_id: None,
        include_subagents: all,
        include_ended: all,
    })?;
    let pipelines: Vec<PipelineSpec> = c.call_as(DaemonCommand::ListPipelines {
        project,
        include_done: all,
    })?;
    if ctx.json {
        print_json(&serde_json::json!({"sessions": sessions, "pipelines": pipelines}));
        return Ok(());
    }
    println!(
        "{:<8} {:<18} {:<7} {:<16} {:<16} {:<22} {:<7} {:<8} STAGE",
        "PANE", "LABEL", "AGENT", "STATE", "PROJECT", "MODEL", "CTX", "TPS"
    );
    for s in &sessions {
        let tag = if s.is_subagent {
            " (sub)"
        } else if s.discovered_only {
            " (tmux)"
        } else {
            ""
        };
        let model_col = match (
            s.model.as_deref().map(str::trim).filter(|v| !v.is_empty()),
            s.effort.as_deref().map(str::trim).filter(|v| !v.is_empty()),
        ) {
            (Some(m), Some(e)) => format!("{m} ({e})"),
            (Some(m), None) => m.to_string(),
            (None, Some(e)) => format!("- ({e})"),
            (None, None) => "-".to_string(),
        };
        let ctx_col = s
            .metrics
            .as_ref()
            .and_then(|m| {
                if let Some(pct) = m.context_used_pct {
                    Some(format!("{pct:.0}%"))
                } else {
                    m.context_used_tokens.map(format_compact_tokens)
                }
            })
            .unwrap_or_else(|| "-".into());
        let tps_col = s
            .metrics
            .as_ref()
            .and_then(|m| m.tps)
            .map(|v| format!("{v:.1}/s"))
            .unwrap_or_else(|| "-".into());
        let label = s
            .tmux_label
            .as_deref()
            .or(s.tmux_target.as_deref())
            .unwrap_or("-");
        println!(
            "{:<8} {:<18} {:<7} {:<16} {:<16} {:<22} {:<7} {:<8} {}{}",
            s.pane.as_ref().map(|p| p.as_str()).unwrap_or("-"),
            label,
            s.agent.as_str(),
            format!("{:?}", s.state),
            s.git_root
                .as_deref()
                .or(s.cwd.as_deref())
                .and_then(|r| Path::new(r).file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "-".into()),
            model_col,
            ctx_col,
            tps_col,
            s.stage
                .as_ref()
                .map(|r| format!("{}/{}", r.pipeline_id, r.stage))
                .unwrap_or_default(),
            tag,
        );
    }
    if !pipelines.is_empty() {
        println!();
        for p in &pipelines {
            let stages: Vec<String> = p
                .stages
                .iter()
                .map(|s| format!("{}:{:?}", s.id, s.status))
                .collect();
            println!(
                "{} [{:?}] {} — {}",
                p.id,
                p.status,
                p.goal,
                stages.join(" → ")
            );
        }
    }
    Ok(())
}

/// `%12` | `s:<id>` | `P-…/<stage>` | agent name (unique in the current project).
fn resolve_selector(c: &mut DaemonClient, sel: &str) -> R<HandoffTarget> {
    if sel.starts_with('%') {
        return Ok(HandoffTarget {
            pane: Some(PaneId(sel.to_string())),
            ..Default::default()
        });
    }
    if let Some(id) = sel.strip_prefix("s:") {
        return Ok(HandoffTarget {
            session_id: Some(SessionId(id.to_string())),
            ..Default::default()
        });
    }
    if let Some((pid, stage)) = sel.split_once('/') {
        let stage = StageKind::parse(stage).ok_or_else(|| err(format!("unknown stage {stage}")))?;
        return Ok(HandoffTarget {
            stage: Some(StageRef {
                pipeline_id: PipelineId(pid.to_string()),
                stage,
            }),
            ..Default::default()
        });
    }
    let agent = AgentKind::parse(sel).ok_or_else(|| err(format!("bad selector {sel}")))?;
    let root = cwd_root();
    let sessions: Vec<SessionRecord> = c.call_as(DaemonCommand::ListSessions {
        project: root,
        host_id: None,
        include_subagents: false,
        include_ended: false,
    })?;
    let live: Vec<&SessionRecord> = sessions
        .iter()
        .filter(|s| s.agent == agent && s.state != SessionState::Ended)
        .collect();
    match live.len() {
        1 => Ok(HandoffTarget {
            session_id: Some(live[0].session_id.clone()),
            ..Default::default()
        }),
        0 => Err(err(format!("no live {agent} session in this project"))),
        _ => Err(err(format!(
            "several {agent} sessions; use %pane or s:<id>"
        ))),
    }
}

fn session_of(c: &mut DaemonClient, t: &HandoffTarget) -> R<SessionId> {
    if let Some(s) = &t.session_id {
        return Ok(s.clone());
    }
    let sessions: Vec<SessionRecord> = c.call_as(DaemonCommand::ListSessions {
        project: None,
        host_id: None,
        include_subagents: false,
        include_ended: false,
    })?;
    if let Some(p) = &t.pane {
        return sessions
            .iter()
            .filter(|s| s.pane.as_ref() == Some(p) && s.state != SessionState::Ended)
            .max_by_key(|s| s.last_event_ms)
            .map(|s| s.session_id.clone())
            .ok_or_else(|| err(format!("no session in pane {p}")));
    }
    if let Some(r) = &t.stage {
        let p: PipelineSpec = c.call_as(DaemonCommand::GetPipeline {
            pipeline_id: r.pipeline_id.clone(),
        })?;
        return p
            .stage(r.stage)
            .and_then(|s| s.session_id.clone())
            .ok_or_else(|| err(format!("stage {} has no session", r.stage)));
    }
    Err(err("cannot resolve the source session"))
}

fn handoff(ctx: &Ctx, a: HandoffArgs) -> R<()> {
    let mut c = client(ctx)?;
    let from_t = resolve_selector(&mut c, &a.from)?;
    let from = session_of(&mut c, &from_t)?;
    let to = resolve_selector(&mut c, &a.to)?;
    let intent: HandoffIntent = serde_json::from_value(serde_json::json!(a.intent))
        .map_err(|_| err("intent: review|implement|continue|ask|fyi"))?;
    let mode: AccessMode = serde_json::from_value(serde_json::json!(a.mode.replace('-', "_")))
        .map_err(|_| err("mode: read_only|write"))?;
    let body = match &a.body_file {
        Some(f) => std::fs::read_to_string(f).map_err(|e| err(format!("{}: {e}", f.display())))?,
        None => {
            let out = Command::new("git")
                .args(["diff", "--stat", "HEAD"])
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    format!("```\n{}\n```", String::from_utf8_lossy(&o.stdout).trim())
                }
                _ => "(no body)".into(),
            }
        }
    };
    let summary = a
        .summary
        .unwrap_or_else(|| format!("handoff from {}", a.from));
    let v = c.call(DaemonCommand::CreateHandoff {
        draft: HandoffDraft {
            from_session: from,
            to,
            intent,
            mode,
            summary,
            body_md: body,
            todo: Vec::new(),
            refs: Vec::new(),
            self_test: None,
            include_diff: None,
            allow_cross_project: None,
            allow_human_session: None,
        },
    })?;
    if ctx.json {
        print_json(&v);
    } else {
        println!(
            "handoff {} → {}",
            v["handoff_id"].as_str().unwrap_or("?"),
            v["delivery"]["status"].as_str().unwrap_or("?")
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// pipelines / debug / review
// ---------------------------------------------------------------------------

fn print_parsed(parsed: &serde_json::Value) {
    println!("playbook: {}", parsed["playbook"].as_str().unwrap_or("?"));
    if let Some(g) = parsed["goal"].as_str() {
        println!("goal:     {g}");
    }
    if let Some(map) = parsed["resolved"].as_object() {
        for (stage, b) in map {
            let shorthand = serde_json::from_value::<StageBinding>(b.clone())
                .map(|b| b.to_shorthand())
                .unwrap_or_else(|_| b.to_string());
            let explicit = parsed["bindings"].get(stage).is_some();
            println!(
                "  {stage:<12} → {shorthand}{}",
                if explicit { "" } else { "  (default)" }
            );
        }
    }
    if let Some(ws) = parsed["warnings"].as_array() {
        for w in ws {
            println!("  ⚠ {w}");
        }
    }
}

fn new_pipeline(
    ctx: &Ctx,
    text: &str,
    project: Option<String>,
    playbook: Option<PlaybookKind>,
    yes: bool,
) -> R<()> {
    let root = project_root(project)?;
    let mut c = client(ctx)?;
    let parsed = c.call(DaemonCommand::ParseUtterance {
        text: text.to_string(),
        playbook,
        project: Some(root.clone()),
    })?;
    let playbook: PlaybookKind = serde_json::from_value(parsed["playbook"].clone())
        .map_err(|e| err(format!("bad parse result: {e}")))?;
    let bindings: BTreeMap<StageKind, StageBinding> =
        serde_json::from_value(parsed["bindings"].clone()).unwrap_or_default();
    let goal = parsed["goal"]
        .as_str()
        .map(|s| s.to_string())
        .unwrap_or_else(|| text.to_string());
    if !ctx.json {
        print_parsed(&parsed);
    }
    let spec: PipelineSpec = c.call_as(DaemonCommand::CreatePipeline {
        req: CreatePipelineReq {
            playbook,
            project_root: root,
            goal,
            bindings,
            options: None,
            source: PipelineSource {
                via: Via::Cli,
                utterance: Some(text.to_string()),
                operator: std::env::var("USER").ok(),
            },
        },
    })?;
    if !yes && !confirm_prompt(&format!("start pipeline {}?", spec.id)) {
        println!(
            "left awaiting confirmation: starfane pipeline confirm {}",
            spec.id
        );
        return Ok(());
    }
    let v = c.call(DaemonCommand::ConfirmPipeline {
        pipeline_id: spec.id.clone(),
        overrides: None,
    })?;
    if ctx.json {
        print_json(&v);
    } else {
        println!(
            "started {} ({})",
            spec.id,
            v["status"].as_str().unwrap_or("?")
        );
    }
    Ok(())
}

fn pipeline_cmd(ctx: &Ctx, id: &str, action: PipelineAction) -> R<()> {
    let v = client(ctx)?.call(DaemonCommand::PipelineAction {
        pipeline_id: PipelineId(id.to_string()),
        action,
    })?;
    if ctx.json {
        print_json(&v);
    } else {
        println!("{} → {}", id, v["status"].as_str().unwrap_or("?"));
    }
    Ok(())
}

fn pipeline(ctx: &Ctx, cmd: PipelineCmd) -> R<()> {
    match cmd {
        PipelineCmd::New {
            utterance,
            project,
            playbook,
            yes,
        } => {
            let pb = match playbook {
                Some(p) => {
                    Some(PlaybookKind::parse(&p).ok_or_else(|| err("playbook: feature|debug"))?)
                }
                None => None,
            };
            new_pipeline(ctx, &utterance, project, pb, yes)
        }
        PipelineCmd::List { all } => {
            let v = client(ctx)?.call(DaemonCommand::ListPipelines {
                project: None,
                include_done: all,
            })?;
            print_json(&v);
            Ok(())
        }
        PipelineCmd::Show { id } => {
            let v = client(ctx)?.call(DaemonCommand::GetPipeline {
                pipeline_id: PipelineId(id),
            })?;
            print_json(&v);
            Ok(())
        }
        PipelineCmd::Confirm { id } => {
            let v = client(ctx)?.call(DaemonCommand::ConfirmPipeline {
                pipeline_id: PipelineId(id.clone()),
                overrides: None,
            })?;
            if ctx.json {
                print_json(&v);
            } else {
                println!("{id} → {}", v["status"].as_str().unwrap_or("?"));
            }
            Ok(())
        }
        PipelineCmd::Approve { id } => pipeline_cmd(ctx, &id, PipelineAction::ApprovePlan),
        PipelineCmd::Reject { id, message } => pipeline_cmd(
            ctx,
            &id,
            match message {
                Some(note) => PipelineAction::RequestChanges { note },
                None => PipelineAction::Cancel,
            },
        ),
        PipelineCmd::Cancel { id } => pipeline_cmd(ctx, &id, PipelineAction::Cancel),
    }
}

fn debug(ctx: &Ctx, a: DebugArgs) -> R<()> {
    match a.words.as_slice() {
        [verb, id] if verb == "continue" => pipeline_cmd(ctx, id, PipelineAction::ContinueDeep),
        [verb, id] if verb == "stop" => pipeline_cmd(ctx, id, PipelineAction::StopDeep),
        words => {
            let text = words.join(" ");
            new_pipeline(ctx, &text, a.project, Some(PlaybookKind::Debug), a.yes)
        }
    }
}

fn review(ctx: &Ctx, cmd: ReviewCmd) -> R<()> {
    let mut c = client(ctx)?;
    let v = match cmd {
        ReviewCmd::Show { id } => c.call(DaemonCommand::GetReview {
            review_id: ReviewId(id),
        })?,
        ReviewCmd::Feedback {
            review,
            finding,
            label,
            message,
        } => {
            let label: FeedbackLabel =
                serde_json::from_value(serde_json::json!(label.replace('-', "_")))
                    .map_err(|_| err("label: valid|false-positive|wontfix"))?;
            c.call(DaemonCommand::ReviewFeedback {
                review_id: ReviewId(review),
                finding_id: FindingId(finding),
                label,
                note: message,
                by: std::env::var("USER").unwrap_or_else(|_| "cli".into()),
            })?
        }
        ReviewCmd::Verdict {
            review,
            finding,
            verdict,
            to,
            message,
        } => {
            let mut j = serde_json::json!({"verdict": verdict.replace('-', "_")});
            if let Some(t) = to {
                j["to"] = serde_json::json!(t);
            }
            let verdict: FalsifierVerdict =
                serde_json::from_value(j).map_err(|e| err(format!("verdict: {e}")))?;
            c.call(DaemonCommand::HumanVerdict {
                review_id: ReviewId(review),
                finding_id: FindingId(finding),
                verdict,
                note: message,
                by: std::env::var("USER").unwrap_or_else(|_| "cli".into()),
            })?
        }
        ReviewCmd::Precision { agent } => {
            let agent = match agent {
                Some(a) => Some(
                    AgentKind::parse_coding_agent(&a)
                        .ok_or_else(|| err(format!("unknown agent {a}")))?,
                ),
                None => None,
            };
            c.call(DaemonCommand::GetPrecision { agent, model: None })?
        }
    };
    print_json(&v);
    Ok(())
}

fn extract_matching_ipv4(
    out_text: &str,
    mut pred: impl FnMut(std::net::Ipv4Addr) -> bool,
) -> Option<String> {
    for line in out_text.lines() {
        let Some((_, after_inet)) = line.split_once("inet ") else {
            continue;
        };
        let Some(token) = after_inet.split_whitespace().next() else {
            continue;
        };
        let ip_str = token.split('/').next().unwrap_or(token);
        if let Ok(v4) = ip_str.parse::<std::net::Ipv4Addr>() {
            if !v4.is_loopback() && pred(v4) {
                return Some(ip_str.to_string());
            }
        }
    }
    None
}

fn detect_easytier_ipv4(cidrs: &[String]) -> Option<String> {
    for (bin, args) in [
        ("ifconfig", &[][..]),
        ("ip", &["-4", "-o", "addr", "show"][..]),
    ] {
        if let Ok(out) = Command::new(bin).args(args).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                if let Some(ip) = extract_matching_ipv4(&s, |v4| {
                    starfane_daemon::config::ipv4_in_cidrs(v4, cidrs)
                }) {
                    return Some(ip);
                }
            }
        }
    }
    None
}

fn detect_tailscale_ipv4() -> Option<String> {
    if let Ok(out) = Command::new("tailscale").args(["ip", "-4"]).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some(ip) = s.lines().map(str::trim).find(|l| !l.is_empty()) {
                return Some(ip.to_string());
            }
        }
    }
    if let Ok(out) = Command::new("ifconfig").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some(ip) = extract_matching_ipv4(&s, |v4| {
                let o = v4.octets();
                o[0] == 100 && (o[1] & 0b1100_0000) == 64
            }) {
                return Some(ip);
            }
        }
    }
    None
}

fn web(ctx: &Ctx, print_url: bool, no_open: bool) -> R<()> {
    // Make sure the daemon (and therefore the token) exists.
    client(ctx)?.call(DaemonCommand::Ping)?;
    let cfg = load_config()?;
    let url = if !cfg.web.auth_enabled {
        let host = if cfg.web.bind == "0.0.0.0" {
            let et = cfg
                .web
                .allow_easytier
                .then(|| detect_easytier_ipv4(&cfg.web.easytier_cidrs))
                .flatten();
            let ts = cfg
                .web
                .allow_tailscale
                .then(detect_tailscale_ipv4)
                .flatten();
            et.or(ts).unwrap_or_else(|| "127.0.0.1".into())
        } else {
            cfg.web.bind.clone()
        };
        format!("http://{host}:{}/", cfg.web.port)
    } else {
        let token = std::fs::read_to_string(paths::web_token_path())
            .map_err(|e| err(format!("read {}: {e}", paths::web_token_path().display())))?;
        format!(
            "http://127.0.0.1:{}/auth?token={}",
            cfg.web.port,
            token.trim()
        )
    };
    if print_url || no_open {
        println!("{url}");
    }
    if !no_open {
        Command::new("open")
            .arg(&url)
            .status()
            .map_err(|e| err(format!("open browser: {e}")))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// tmux backup / restore (daemon-preferred, offline-capable)
// ---------------------------------------------------------------------------

fn offline_tmux(cfg: &StarfaneConfig) -> starfane_tmux::Tmux {
    starfane_tmux::Tmux::new(PathBuf::from(cfg.tmux_bin()), cfg.tmux_socket())
}

fn offline_zellij(cfg: &StarfaneConfig) -> Option<starfane_tmux::ZellijMux> {
    if !cfg.zellij.enabled {
        return None;
    }
    let zj = starfane_tmux::ZellijMux::new(PathBuf::from(cfg.zellij_bin()));
    use starfane_tmux::TerminalMux;
    zj.available().then_some(zj)
}

fn normalize_opt_arg(raw: Option<String>) -> Option<String> {
    raw.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

use starfane_daemon::core::{AllHostsBackupReport, HostBackupOutcome, HostBackupStatus};

fn tmux_cmd(ctx: &Ctx, cmd: TmuxCmd) -> R<()> {
    match cmd {
        TmuxCmd::Backup {
            host,
            all_hosts,
            force,
        } => {
            let host_id = normalize_opt_arg(host);
            let requires_daemon = all_hosts || host_id.as_deref().is_some_and(|h| h != "local");
            match DaemonClient::connect(&ctx.socket, false) {
                Ok(mut c) => {
                    let v = c.call(DaemonCommand::TmuxBackup {
                        force,
                        host_id: host_id.clone(),
                        all_hosts,
                    })?;
                    if ctx.json {
                        print_json(&v);
                    } else if all_hosts {
                        let rep: AllHostsBackupReport = serde_json::from_value(v)
                            .map_err(|e| err(format!("parse multi-host backup response: {e}")))?;
                        for line in format_all_hosts_backup_lines(&rep) {
                            println!("{line}");
                        }
                    } else if host_id.is_some() {
                        let out: HostBackupOutcome = serde_json::from_value(v)
                            .map_err(|e| err(format!("parse host backup response: {e}")))?;
                        for line in format_host_backup_outcome_lines(&out) {
                            println!("{line}");
                        }
                    } else {
                        let out: starfane_tmux::BackupSaveOutcome = serde_json::from_value(v)
                            .map_err(|e| err(format!("parse backup response: {e}")))?;
                        print_backup_outcome(&out);
                    }
                    return Ok(());
                }
                Err(e) if requires_daemon => return Err(e.into()),
                Err(_) => {}
            }
            let cfg = load_config()?;
            let tmux = offline_tmux(&cfg);
            let zellij = offline_zellij(&cfg);
            let (windows, panes, clients, tmux_ok) =
                match (tmux.list_windows(), tmux.list_panes(), tmux.list_clients()) {
                    (Ok(w), Ok(p), Ok(c)) => (w, p, c, true),
                    (Err(_), _, _) | (_, Err(_), _) | (_, _, Err(_)) if zellij.is_some() => {
                        (Vec::new(), Vec::new(), Vec::new(), false)
                    }
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                        return Err(err(e.to_string()));
                    }
                };
            let discovered = if panes.is_empty() {
                Vec::new()
            } else {
                tmux.discover_panes_from(
                    &panes,
                    starfane_tmux::DiscoverOptions {
                        include_shell_panes: false,
                    },
                )
            };
            let mut hints = std::collections::HashMap::new();
            for dp in discovered {
                if !dp.pane_dead && !dp.agent.is_shell() {
                    hints.insert(
                        dp.pane_id,
                        starfane_tmux::PaneAgentHint {
                            agent: dp.agent,
                            resume_id: dp.codex_resume_id,
                            model: dp.model,
                            ..Default::default()
                        },
                    );
                }
            }
            if let Some(ref zj) = zellij {
                use starfane_tmux::TerminalMux;
                if let Ok(zj_panes) = zj.list_panes() {
                    for dp in zj.discover_panes_from(
                        &zj_panes,
                        starfane_tmux::DiscoverOptions {
                            include_shell_panes: false,
                        },
                    ) {
                        if !dp.pane_dead && !dp.agent.is_shell() {
                            hints
                                .entry(dp.pane_id)
                                .or_insert(starfane_tmux::PaneAgentHint {
                                    agent: dp.agent,
                                    resume_id: dp.codex_resume_id,
                                    model: dp.model,
                                    ..Default::default()
                                });
                        }
                    }
                }
            }
            let mut snap = starfane_tmux::build_snapshot(
                &windows,
                &panes,
                &clients,
                &hints,
                &cfg.tmux.backup.exclude_sessions,
                now_ms_cli(),
            );
            if let Some(ref zj) = zellij {
                match starfane_tmux::capture_zellij_backup_sessions(zj, &hints) {
                    Ok(mut zj_sessions) => {
                        zj_sessions.retain(|s| {
                            !cfg.tmux
                                .backup
                                .exclude_sessions
                                .iter()
                                .any(|ex| ex == &s.name)
                        });
                        snap.zellij_sessions = zj_sessions;
                    }
                    Err(e) if !tmux_ok => return Err(err(format!("backup zellij: {e}"))),
                    Err(e) => eprintln!("warning: zellij backup skipped: {e}"),
                }
            }
            let store = starfane_daemon::store::Store::new(paths::state_dir());
            store
                .ensure_dirs()
                .map_err(|e| err(format!("init store: {e}")))?;
            store
                .migrate_legacy_tmux_backups_if_needed(cfg.tmux.backup.max_snapshots)
                .map_err(|e| err(format!("migrate legacy tmux backups: {e}")))?;
            let out = store
                .save_tmux_snapshot_with_guard("local", &snap, cfg.tmux.backup.max_snapshots, force)
                .map_err(|e| err(format!("save snapshot: {e}")))?;
            if ctx.json {
                print_json(&serde_json::to_value(&out).unwrap_or_default());
            } else {
                print_backup_outcome(&out);
            }
            Ok(())
        }
        TmuxCmd::Restore {
            host,
            file,
            mode,
            no_agents,
            dry_run,
        } => {
            let host_id = normalize_opt_arg(host);
            let parsed_mode = mode
                .as_deref()
                .map(|m| m.parse::<starfane_tmux::RestoreMode>().map_err(err))
                .transpose()?;
            let restore_agents_override = no_agents.then_some(false);
            let should_try_daemon = host_id.is_some() || (!no_agents && !dry_run);
            let requires_daemon = host_id.as_deref().is_some_and(|h| h != "local");
            if should_try_daemon {
                match DaemonClient::connect(&ctx.socket, false) {
                    Ok(mut c) => {
                        let v = c.call(DaemonCommand::TmuxRestore {
                            file: file.as_ref().map(|p| p.to_string_lossy().into_owned()),
                            restore_agents: restore_agents_override,
                            restore_mode: mode,
                            dry_run,
                            host_id,
                        })?;
                        if ctx.json {
                            print_json(&v);
                        } else {
                            let rep: starfane_tmux::RestoreReport = serde_json::from_value(v)
                                .map_err(|e| err(format!("parse restore response: {e}")))?;
                            print_restore_report(&rep);
                        }
                        return Ok(());
                    }
                    Err(e) if requires_daemon => return Err(e.into()),
                    Err(_) => {}
                }
            }
            let cfg = load_config()?;
            let dir = paths::tmux_backups_dir();
            let store = starfane_daemon::store::Store::new(paths::state_dir());
            let db_exists = store.db_path().is_file();
            let load_disk = |resolved: PathBuf| -> Result<(PathBuf, starfane_tmux::TmuxBackupSnapshot), CliError> {
                let s = starfane_tmux::load_snapshot_file(&resolved)
                    .map_err(|e| err(format!("load {}: {e}", resolved.display())))?;
                Ok((resolved, s))
            };
            let (snap_path, snap) = match file {
                Some(p) => {
                    let raw = p.to_string_lossy().into_owned();
                    if let Some((loc_host, file_name)) =
                        starfane_daemon::db::parse_db_snapshot_locator(&raw)
                    {
                        if loc_host != "local" {
                            return Err(err(format!(
                                "offline restore only supports local snapshots, got host {loc_host}"
                            )));
                        }
                        if !db_exists {
                            return Err(err(format!("tmux backup not found: {raw}")));
                        }
                        store
                            .load_tmux_snapshot_by_name(&loc_host, &file_name)
                            .map_err(|e| err(format!("load {raw}: {e}")))?
                            .ok_or_else(|| err(format!("tmux backup not found: {raw}")))?
                    } else if !p.is_absolute() && p.components().count() == 1 && db_exists {
                        match store
                            .load_tmux_snapshot_by_name("local", &raw)
                            .map_err(|e| err(format!("load {raw}: {e}")))?
                        {
                            Some(found) => found,
                            None => load_disk(dir.join(p))?,
                        }
                    } else {
                        let resolved = if p.is_absolute() || p.components().count() > 1 {
                            p
                        } else {
                            dir.join(p)
                        };
                        load_disk(resolved)?
                    }
                }
                None => {
                    let db_hit = if db_exists {
                        store
                            .load_latest_tmux_snapshot("local")
                            .map_err(|e| err(format!("load latest snapshot: {e}")))?
                    } else {
                        None
                    };
                    match db_hit {
                        Some(found) => found,
                        None => starfane_tmux::load_latest_snapshot(&dir)
                            .map_err(|e| err(format!("load latest snapshot: {e}")))?
                            .ok_or_else(|| {
                                err(format!(
                                    "no tmux backup snapshot found in {} or {}",
                                    store.db_path().display(),
                                    dir.display()
                                ))
                            })?,
                    }
                }
            };
            let tmux = offline_tmux(&cfg);
            let zellij = offline_zellij(&cfg);
            let opts = starfane_tmux::RestoreOptions {
                restore_agents: restore_agents_override.unwrap_or(cfg.tmux.backup.restore_agents),
                restore_mode: parsed_mode.unwrap_or(cfg.tmux.backup.restore_mode),
                restore_bypass_permissions: cfg.tmux.backup.restore_bypass_permissions,
                dry_run,
                claude_bin: cfg.agent_bin(AgentKind::Claude),
                codex_bin: cfg.agent_bin(AgentKind::Codex),
                agy_bin: cfg.agent_bin(AgentKind::Agy),
                dsh_bin: cfg.agent_bin(AgentKind::Dsh),
                starfane_bin: std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "starfane".into()),
            };
            let mut rep = if snap.sessions.is_empty() && !snap.zellij_sessions.is_empty() {
                match tmux.restore_snapshot(&snap, &opts) {
                    Ok(r) => r,
                    Err(_) if zellij.is_some() => starfane_tmux::RestoreReport {
                        dry_run,
                        snapshot_path: None,
                        restored_sessions: Vec::new(),
                        skipped_sessions: Vec::new(),
                        restored_windows: 0,
                        restored_panes: 0,
                        resumed_agents: Vec::new(),
                        warnings: Vec::new(),
                        restored_zellij_sessions: Vec::new(),
                        skipped_zellij_sessions: Vec::new(),
                        zellij_warnings: Vec::new(),
                    },
                    Err(e) => return Err(err(format!("restore tmux: {e}"))),
                }
            } else {
                tmux.restore_snapshot(&snap, &opts)
                    .map_err(|e| err(format!("restore tmux: {e}")))?
            };
            if !snap.zellij_sessions.is_empty() {
                if let Some(ref zj) = zellij {
                    let (restored, skipped, warnings) =
                        starfane_tmux::restore_zellij_sessions(zj, &snap.zellij_sessions, &opts);
                    rep.restored_zellij_sessions = restored;
                    rep.skipped_zellij_sessions = skipped;
                    rep.zellij_warnings = warnings;
                } else {
                    rep.zellij_warnings.push(format!(
                        "skipped {} zellij session(s): local zellij mux is disabled or unavailable",
                        snap.zellij_sessions.len()
                    ));
                }
            }
            rep.snapshot_path = Some(snap_path);
            if ctx.json {
                print_json(&serde_json::to_value(&rep).unwrap_or_default());
            } else {
                print_restore_report(&rep);
            }
            Ok(())
        }
        TmuxCmd::Backups { host, all_hosts } => {
            let host_id = normalize_opt_arg(host);
            let requires_daemon = all_hosts || host_id.as_deref().is_some_and(|h| h != "local");
            match DaemonClient::connect(&ctx.socket, false) {
                Ok(mut c) => {
                    let v = c.call(DaemonCommand::ListTmuxBackups {
                        host_id: host_id.clone(),
                        all_hosts,
                    })?;
                    if ctx.json {
                        print_json(&v);
                        return Ok(());
                    }
                    if all_hosts {
                        let hosts_val = v.get("hosts").cloned().unwrap_or(v);
                        let list: Vec<HostBackupStatus> = serde_json::from_value(hosts_val)
                            .map_err(|e| {
                                err(format!("parse multi-host backup status response: {e}"))
                            })?;
                        for line in format_host_backups_status_lines(&list) {
                            println!("{line}");
                        }
                        return Ok(());
                    }
                    let backups_val = v.get("backups").cloned().unwrap_or(v);
                    let list: Vec<starfane_tmux::SnapshotSummary> =
                        serde_json::from_value(backups_val)
                            .map_err(|e| err(format!("parse backups list response: {e}")))?;
                    if list.is_empty() {
                        println!(
                            "no tmux snapshots for host {}",
                            host_id.as_deref().unwrap_or("local")
                        );
                        return Ok(());
                    }
                    for line in format_backups_table(&list) {
                        println!("{line}");
                    }
                    return Ok(());
                }
                Err(e) if requires_daemon => return Err(e.into()),
                Err(_) => {}
            }
            let store = starfane_daemon::store::Store::new(paths::state_dir());
            let dir = paths::tmux_backups_dir();
            let list = if store.db_path().is_file() {
                let db_list = store
                    .list_tmux_snapshots("local")
                    .map_err(|e| err(format!("list snapshots: {e}")))?;
                if !db_list.is_empty() {
                    db_list
                } else {
                    starfane_tmux::list_snapshots(&dir)
                        .map_err(|e| err(format!("list snapshots: {e}")))?
                }
            } else {
                starfane_tmux::list_snapshots(&dir)
                    .map_err(|e| err(format!("list snapshots: {e}")))?
            };
            if ctx.json {
                print_json(&serde_json::to_value(&list).unwrap_or_default());
                return Ok(());
            }
            if list.is_empty() {
                println!(
                    "no tmux snapshots under {} or {}",
                    store.db_path().display(),
                    dir.display()
                );
                return Ok(());
            }
            for line in format_backups_table(&list) {
                println!("{line}");
            }
            Ok(())
        }
    }
}

fn now_ms_cli() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn format_backups_table(list: &[starfane_tmux::SnapshotSummary]) -> Vec<String> {
    let show_zellij = list.iter().any(|item| item.zellij_session_count > 0);
    let show_breakdown = list.iter().any(|item| {
        item.suspended_agent_count > 0
            || item.active_agent_count > 0
            || item.non_resumable_agent_count > 0
    });
    let mut lines = Vec::with_capacity(list.len() + 1);
    match (show_breakdown, show_zellij) {
        (true, true) => {
            lines.push(format!(
                "{:<28} {:<15} {:<8} {:<8} {:<6} {:<10} {:<11} {:<8} ZJ_SESS",
                "FILE", "CREATED_MS", "SESS", "WIN", "PANE", "RESUMABLE", "SUSP/ACT", "NON_RES"
            ));
            for item in list {
                let susp_act =
                    format!("{}/{}", item.suspended_agent_count, item.active_agent_count);
                lines.push(format!(
                    "{:<28} {:<15} {:<8} {:<8} {:<6} {:<10} {:<11} {:<8} {}",
                    item.file_name,
                    item.created_ms,
                    item.session_count,
                    item.window_count,
                    item.pane_count,
                    item.resumable_agent_count,
                    susp_act,
                    item.non_resumable_agent_count,
                    item.zellij_session_count
                ));
            }
        }
        (true, false) => {
            lines.push(format!(
                "{:<28} {:<15} {:<8} {:<8} {:<6} {:<10} {:<11} NON_RES",
                "FILE", "CREATED_MS", "SESS", "WIN", "PANE", "RESUMABLE", "SUSP/ACT"
            ));
            for item in list {
                let susp_act =
                    format!("{}/{}", item.suspended_agent_count, item.active_agent_count);
                lines.push(format!(
                    "{:<28} {:<15} {:<8} {:<8} {:<6} {:<10} {:<11} {}",
                    item.file_name,
                    item.created_ms,
                    item.session_count,
                    item.window_count,
                    item.pane_count,
                    item.resumable_agent_count,
                    susp_act,
                    item.non_resumable_agent_count
                ));
            }
        }
        (false, true) => {
            lines.push(format!(
                "{:<28} {:<15} {:<8} {:<8} {:<6} {:<10} ZJ_SESS",
                "FILE", "CREATED_MS", "SESS", "WIN", "PANE", "RESUMABLE"
            ));
            for item in list {
                lines.push(format!(
                    "{:<28} {:<15} {:<8} {:<8} {:<6} {:<10} {}",
                    item.file_name,
                    item.created_ms,
                    item.session_count,
                    item.window_count,
                    item.pane_count,
                    item.resumable_agent_count,
                    item.zellij_session_count
                ));
            }
        }
        (false, false) => {
            lines.push(format!(
                "{:<28} {:<15} {:<8} {:<8} {:<6} RESUMABLE",
                "FILE", "CREATED_MS", "SESS", "WIN", "PANE"
            ));
            for item in list {
                lines.push(format!(
                    "{:<28} {:<15} {:<8} {:<8} {:<6} {}",
                    item.file_name,
                    item.created_ms,
                    item.session_count,
                    item.window_count,
                    item.pane_count,
                    item.resumable_agent_count
                ));
            }
        }
    }
    lines
}

fn format_backup_outcome(out: &starfane_tmux::BackupSaveOutcome) -> String {
    let zj_suffix = if out.zellij_session_count > 0 {
        format!(", zellij_sessions={}", out.zellij_session_count)
    } else {
        String::new()
    };
    if out.saved {
        format!(
            "saved snapshot {} (sessions={}, windows={}, panes={}, resumable_agents={}{})",
            out.path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| out.latest_path.display().to_string()),
            out.session_count,
            out.window_count,
            out.pane_count,
            out.resumable_agent_count,
            zj_suffix,
        )
    } else {
        format!(
            "skipped snapshot ({}): sessions={}, windows={}, panes={}, resumable_agents={}{}",
            out.skipped_reason.as_deref().unwrap_or("skipped"),
            out.session_count,
            out.window_count,
            out.pane_count,
            out.resumable_agent_count,
            zj_suffix,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn format_backup_readiness_lines(
    resumable_agent_count: usize,
    suspended_agent_count: usize,
    active_agent_count: usize,
    non_resumable_agent_count: usize,
    working_count: usize,
    non_resumable_sessions: &[String],
    working_sessions: &[String],
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "  ✅ 可恢复 {}（休眠 {} / 活跃 {}）",
        resumable_agent_count, suspended_agent_count, active_agent_count
    ));
    if working_count > 0 {
        let sess_suffix = if working_sessions.is_empty() {
            String::new()
        } else {
            format!(": {}", working_sessions.join(", "))
        };
        lines.push(format!(
            "  ⚠ {} 个会话正在运行中（建议等待完成或先休眠后再重启）{}",
            working_count, sess_suffix
        ));
    }
    if non_resumable_agent_count > 0 {
        let sess_suffix = if non_resumable_sessions.is_empty() {
            String::new()
        } else {
            format!(": {}", non_resumable_sessions.join(", "))
        };
        lines.push(format!(
            "  ⚠ {} 个会话缺少 resume_id 不可自动续聊{}",
            non_resumable_agent_count, sess_suffix
        ));
    }
    lines
}

fn format_host_backup_outcome_lines(out: &HostBackupOutcome) -> Vec<String> {
    let label = if out.display_name.is_empty() || out.display_name == out.host_id {
        out.host_id.clone()
    } else {
        format!("{} ({})", out.display_name, out.host_id)
    };
    let status = if out.online { "online" } else { "offline" };
    let mut lines = vec![format!("[{label} · {status}]")];
    if let Some(ref e) = out.error {
        lines.push(format!("  ✗ error: {e}"));
    } else {
        lines.push(format!("  {}", format_backup_outcome(&out.outcome)));
        lines.extend(format_backup_readiness_lines(
            out.outcome.resumable_agent_count,
            out.outcome.suspended_agent_count,
            out.outcome.active_agent_count,
            out.outcome.non_resumable_agent_count,
            out.working_count,
            &out.non_resumable_sessions,
            &[],
        ));
    }
    lines
}

fn format_all_hosts_backup_lines(rep: &AllHostsBackupReport) -> Vec<String> {
    let mut lines = vec![format!(
        "multi-host backup: {} host(s), saved={}, failed={}",
        rep.hosts.len(),
        rep.saved_count,
        rep.failed_count
    )];
    for host in &rep.hosts {
        lines.extend(format_host_backup_outcome_lines(host));
    }
    lines
}

fn format_host_backups_status_lines(list: &[HostBackupStatus]) -> Vec<String> {
    if list.is_empty() {
        return vec!["no host backup status available".into()];
    }
    let mut lines = Vec::new();
    for h in list {
        let label = if h.display_name.is_empty() || h.display_name == h.host_id {
            h.host_id.clone()
        } else {
            format!("{} ({})", h.display_name, h.host_id)
        };
        let status = if h.online { "online" } else { "offline" };
        let rec_tag = if h.reboot_restore_recommended {
            " · ⚡ REBOOT RESTORE RECOMMENDED"
        } else {
            ""
        };
        lines.push(format!(
            "[{label} · {} · {status}] live={}, working={}{rec_tag}",
            h.kind, h.live_session_count, h.working_count
        ));
        if h.has_snapshot {
            lines.push(format!(
                "  snapshot: sessions={}, windows={}, panes={}, zellij_sessions={}, auto_restore={}",
                h.session_count,
                h.window_count,
                h.pane_count,
                h.zellij_session_count,
                h.auto_restore_on_reboot
            ));
            lines.extend(format_backup_readiness_lines(
                h.resumable_agent_count,
                h.suspended_agent_count,
                h.active_agent_count,
                h.non_resumable_agent_count,
                h.working_count,
                &h.non_resumable_sessions,
                &h.working_sessions,
            ));
        } else {
            lines.push("  snapshot: none".into());
        }
    }
    lines
}

fn print_backup_outcome(out: &starfane_tmux::BackupSaveOutcome) {
    println!("{}", format_backup_outcome(out));
    for line in format_backup_readiness_lines(
        out.resumable_agent_count,
        out.suspended_agent_count,
        out.active_agent_count,
        out.non_resumable_agent_count,
        0,
        &[],
        &[],
    ) {
        println!("{line}");
    }
}

fn format_restore_report_lines(rep: &starfane_tmux::RestoreReport) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "{}restore from {}:",
        if rep.dry_run { "[dry-run] " } else { "" },
        rep.snapshot_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "latest.json".into())
    ));
    lines.push(format!(
        "  restored_sessions: {}",
        if rep.restored_sessions.is_empty() {
            "-".into()
        } else {
            rep.restored_sessions.join(", ")
        }
    ));
    if !rep.skipped_sessions.is_empty() {
        lines.push(format!(
            "  skipped_sessions:  {}",
            rep.skipped_sessions.join(", ")
        ));
    }
    lines.push(format!(
        "  windows={}, panes={}, resumed_agents={}",
        rep.restored_windows,
        rep.restored_panes,
        rep.resumed_agents.len()
    ));
    for a in &rep.resumed_agents {
        let mode_tag = if a.restored_suspended {
            "suspended"
        } else {
            "active"
        };
        lines.push(format!(
            "    - {}:{} ({}) [{}] -> {}",
            a.session_name, a.window_name, a.agent, mode_tag, a.command
        ));
    }
    if !rep.restored_zellij_sessions.is_empty() {
        lines.push(format!(
            "  restored_zellij_sessions: {}",
            rep.restored_zellij_sessions.join(", ")
        ));
    }
    if !rep.skipped_zellij_sessions.is_empty() {
        lines.push(format!(
            "  skipped_zellij_sessions:  {}",
            rep.skipped_zellij_sessions.join(", ")
        ));
    }
    for w in &rep.warnings {
        lines.push(format!("  ⚠ {w}"));
    }
    for w in &rep.zellij_warnings {
        lines.push(format!("  ⚠ [zellij] {w}"));
    }
    lines
}

fn print_restore_report(rep: &starfane_tmux::RestoreReport) {
    for line in format_restore_report_lines(rep) {
        println!("{line}");
    }
}

fn resolve_session_id_or_fallback(c: &mut DaemonClient, sel: &str) -> R<SessionId> {
    let trimmed = sel.trim();
    match resolve_selector(c, trimmed).and_then(|t| session_of(c, &t)) {
        Ok(id) => Ok(id),
        Err(orig_err) => {
            let sessions: Vec<SessionRecord> = c.call_as(DaemonCommand::ListSessions {
                project: None,
                host_id: None,
                include_subagents: false,
                include_ended: false,
            })?;
            sessions
                .iter()
                .filter(|s| {
                    !s.is_subagent
                        && s.state != SessionState::Ended
                        && (s.session_id.as_str() == trimmed
                            || s.pane.as_ref().is_some_and(|p| p.as_str() == trimmed))
                })
                .max_by_key(|s| s.last_event_ms)
                .map(|s| s.session_id.clone())
                .ok_or(orig_err)
        }
    }
}

fn migrate_mode_name(m: starfane_daemon::migrate::MigrateMode) -> &'static str {
    match m {
        starfane_daemon::migrate::MigrateMode::Native => "native",
        starfane_daemon::migrate::MigrateMode::Handoff => "handoff",
    }
}

fn code_sync_name(s: starfane_daemon::migrate::CodeSyncMode) -> &'static str {
    match s {
        starfane_daemon::migrate::CodeSyncMode::Rsync => "rsync",
        starfane_daemon::migrate::CodeSyncMode::None => "none",
    }
}

fn migrate_stage_name(st: starfane_daemon::migrate::MigrateStage) -> &'static str {
    match st {
        starfane_daemon::migrate::MigrateStage::Preflight => "preflight",
        starfane_daemon::migrate::MigrateStage::SuspendSource => "suspend_source",
        starfane_daemon::migrate::MigrateStage::SyncCode => "sync_code",
        starfane_daemon::migrate::MigrateStage::TransferState => "transfer_state",
        starfane_daemon::migrate::MigrateStage::LaunchTarget => "launch_target",
        starfane_daemon::migrate::MigrateStage::VerifyTarget => "verify_target",
    }
}

fn format_bytes_cli(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    if bytes < 1024 * 1024 {
        return format!("{:.1} KB", bytes as f64 / 1024.0);
    }
    if bytes < 1024 * 1024 * 1024 {
        return format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0));
    }
    format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn migrate(ctx: &Ctx, a: MigrateArgs) -> R<()> {
    let target_host = a.to.trim();
    if target_host.is_empty() {
        return Err(err("--to <host> cannot be empty"));
    }

    let mut c = client(ctx)?;
    let session_id = resolve_session_id_or_fallback(&mut c, &a.session)?;

    if a.dry_run {
        let rep: starfane_daemon::migrate::MigratePreflightReport =
            c.call_as(DaemonCommand::MigratePreflight {
                session_id,
                target_host: HostId::new(target_host),
                target_dir: a.dir,
                mode: a.mode,
                code_sync: a.sync,
            })?;
        if ctx.json {
            print_json(&serde_json::to_value(&rep).unwrap_or_default());
            return Ok(());
        }
        println!(
            "[dry-run] migration preflight: {} ({}) {} -> {}",
            rep.session_id, rep.agent, rep.source_host, rep.target_host
        );
        println!("  source_cwd:       {}", rep.source_cwd);
        println!("  target_dir:       {}", rep.target_dir);
        println!(
            "  target_dir_state: exists={}, has_files={}",
            rep.target_dir_exists, rep.target_dir_has_files
        );
        if let Some(bytes) = rep.estimated_code_bytes {
            println!("  estimated_code:   {}", format_bytes_cli(bytes));
        }
        if let Some(ref rid) = rep.resume_id {
            println!("  resume_id:        {rid}");
        }
        println!(
            "  allowed_on_host:  {}",
            if rep.agent_allowed_on_target {
                "yes"
            } else {
                "NO (blocked by allowed_hosts policy)"
            }
        );
        println!(
            "  native:           {}",
            if rep.can_native {
                "available".to_string()
            } else {
                format!(
                    "unavailable ({})",
                    rep.native_block_reason.as_deref().unwrap_or("blocked")
                )
            }
        );
        println!(
            "  rsync:            {}",
            if rep.can_rsync {
                "available".to_string()
            } else {
                format!(
                    "unavailable ({})",
                    rep.rsync_block_reason.as_deref().unwrap_or("blocked")
                )
            }
        );
        println!(
            "  defaults:         mode={}, sync={}",
            migrate_mode_name(rep.default_mode),
            code_sync_name(rep.default_code_sync)
        );
        for w in &rep.warnings {
            println!("  ⚠ {w}");
        }
        return Ok(());
    }

    let mut job: starfane_daemon::migrate::MigrateJobRecord =
        c.call_as(DaemonCommand::MigrateSession {
            session_id,
            target_host: HostId::new(target_host),
            target_dir: a.dir,
            mode: a.mode,
            code_sync: a.sync,
            suspend_source: !a.no_suspend,
            tmux_session: a.tmux_session,
            window_name: a.name,
            extra_excludes: Vec::new(),
            model: None,
            effort: None,
        })?;

    if !ctx.json {
        println!(
            "Migrating {} ({}) {} -> {} [job {}, mode={}, sync={}]",
            job.source_session_id,
            job.agent,
            job.source_host,
            job.target_host,
            job.job_id,
            migrate_mode_name(job.mode),
            code_sync_name(job.code_sync)
        );
    }

    let mut seen_states: Vec<(String, String)> = Vec::new();
    let print_new_steps = |j: &starfane_daemon::migrate::MigrateJobRecord,
                           seen: &mut Vec<(String, String)>| {
        if ctx.json {
            return;
        }
        for (idx, step) in j.steps.iter().enumerate() {
            let cur = (step.status.clone(), step.message.clone());
            let changed = seen.get(idx) != Some(&cur);
            if !changed {
                continue;
            }
            if idx < seen.len() {
                seen[idx] = cur;
            } else {
                while seen.len() < idx {
                    seen.push((String::new(), String::new()));
                }
                seen.push(cur);
            }
            let icon = match step.status.as_str() {
                "done" => "✓",
                "skipped" => "-",
                "failed" => "✕",
                _ => "⏳",
            };
            println!(
                "  {icon} [{}] {} ({})",
                migrate_stage_name(step.stage),
                step.message,
                step.status
            );
        }
    };

    loop {
        print_new_steps(&job, &mut seen_states);
        match job.status {
            starfane_daemon::migrate::MigrateJobStatus::Done => {
                if ctx.json {
                    print_json(&serde_json::to_value(&job).unwrap_or_default());
                    return Ok(());
                }
                println!("Migration complete:");
                if let Some(ref sid) = job.target_session_id {
                    println!("  target_session: {sid}");
                }
                if let Some(ref pane) = job.target_pane_id {
                    println!("  target_pane:    {pane}");
                }
                if let Some(ref tmux) = job.target_tmux_target {
                    println!("  tmux_target:    {tmux}");
                }
                println!("  target_dir:     {}", job.target_dir);
                for w in &job.warnings {
                    println!("  ⚠ {w}");
                }
                return Ok(());
            }
            starfane_daemon::migrate::MigrateJobStatus::Failed => {
                if ctx.json {
                    print_json(&serde_json::to_value(&job).unwrap_or_default());
                }
                return Err(err(job
                    .error
                    .unwrap_or_else(|| "migration job failed".into())));
            }
            starfane_daemon::migrate::MigrateJobStatus::Queued
            | starfane_daemon::migrate::MigrateJobStatus::Running => {
                std::thread::sleep(std::time::Duration::from_millis(500));
                job = c.call_as(DaemonCommand::GetMigrationJob {
                    job_id: job.job_id.clone(),
                })?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_restore_and_list_formatting_includes_zellij_when_nonzero() {
        let mut out = starfane_tmux::BackupSaveOutcome {
            saved: true,
            skipped_reason: None,
            path: Some(PathBuf::from("/tmp/snapshot-1.json")),
            latest_path: PathBuf::from("/tmp/latest.json"),
            session_count: 1,
            window_count: 2,
            pane_count: 3,
            resumable_agent_count: 1,
            zellij_session_count: 0,
            ..Default::default()
        };
        let plain = format_backup_outcome(&out);
        assert!(!plain.contains("zellij_sessions"));

        out.zellij_session_count = 2;
        let with_zj = format_backup_outcome(&out);
        assert!(with_zj.contains("zellij_sessions=2"), "{with_zj}");

        out.saved = false;
        out.skipped_reason = Some("unchanged".into());
        let skipped_zj = format_backup_outcome(&out);
        assert!(skipped_zj.contains("zellij_sessions=2"), "{skipped_zj}");

        let rep = starfane_tmux::RestoreReport {
            dry_run: false,
            snapshot_path: Some(PathBuf::from("/tmp/latest.json")),
            restored_sessions: vec!["main".into()],
            skipped_sessions: Vec::new(),
            restored_windows: 1,
            restored_panes: 1,
            resumed_agents: Vec::new(),
            warnings: Vec::new(),
            restored_zellij_sessions: vec!["work".into()],
            skipped_zellij_sessions: vec!["dev".into()],
            zellij_warnings: vec!["minor zj warn".into()],
        };
        let rep_lines = format_restore_report_lines(&rep);
        assert!(rep_lines
            .iter()
            .any(|l| l.contains("restored_zellij_sessions: work")));
        assert!(rep_lines
            .iter()
            .any(|l| l.contains("skipped_zellij_sessions:  dev")));
        assert!(rep_lines
            .iter()
            .any(|l| l.contains("⚠ [zellij] minor zj warn")));

        let sum = starfane_tmux::SnapshotSummary {
            file_name: "snapshot-1.json".into(),
            path: PathBuf::from("/tmp/snapshot-1.json"),
            created_ms: 1_760_000_000_000,
            session_count: 1,
            window_count: 2,
            pane_count: 3,
            resumable_agent_count: 1,
            zellij_session_count: 2,
            ..Default::default()
        };
        let tbl = format_backups_table(&[sum]);
        assert!(tbl[0].contains("ZJ_SESS"));
        assert!(tbl[1].ends_with(" 2"));
    }

    #[test]
    fn cli_parses_service_and_multi_host_tmux_flags() {
        let c1 = Cli::try_parse_from(["starfane", "service", "install", "--json"]).unwrap();
        assert!(c1.json);
        assert!(matches!(
            c1.command,
            Cmd::Service {
                cmd: ServiceCmd::Install
            }
        ));

        let c2 = Cli::try_parse_from(["starfane", "service", "uninstall"]).unwrap();
        assert!(matches!(
            c2.command,
            Cmd::Service {
                cmd: ServiceCmd::Uninstall
            }
        ));

        let c3 = Cli::try_parse_from(["starfane", "service", "status", "--json"]).unwrap();
        assert!(c3.json);
        assert!(matches!(
            c3.command,
            Cmd::Service {
                cmd: ServiceCmd::Status
            }
        ));

        let c4 = Cli::try_parse_from(["starfane", "service", "restart", "--json"]).unwrap();
        assert!(c4.json);
        assert!(matches!(
            c4.command,
            Cmd::Service {
                cmd: ServiceCmd::Restart
            }
        ));

        let b1 = Cli::try_parse_from(["starfane", "tmux", "backup", "--host", "gpu-1", "--force"])
            .unwrap();
        assert!(matches!(
            b1.command,
            Cmd::Tmux {
                cmd: TmuxCmd::Backup {
                    host: Some(ref h),
                    all_hosts: false,
                    force: true,
                }
            } if h == "gpu-1"
        ));

        let b2 = Cli::try_parse_from(["starfane", "tmux", "backup", "--all-hosts"]).unwrap();
        assert!(matches!(
            b2.command,
            Cmd::Tmux {
                cmd: TmuxCmd::Backup {
                    host: None,
                    all_hosts: true,
                    force: false,
                }
            }
        ));
        assert!(Cli::try_parse_from([
            "starfane",
            "tmux",
            "backup",
            "--host",
            "local",
            "--all-hosts"
        ])
        .is_err());

        let r1 = Cli::try_parse_from([
            "starfane",
            "tmux",
            "restore",
            "--host",
            "gpu-1",
            "--mode",
            "suspended",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            r1.command,
            Cmd::Tmux {
                cmd: TmuxCmd::Restore {
                    host: Some(ref h),
                    mode: Some(ref m),
                    dry_run: true,
                    no_agents: false,
                    ..
                }
            } if h == "gpu-1" && m == "suspended"
        ));
        assert!(Cli::try_parse_from(["starfane", "tmux", "restore", "--mode", "invalid"]).is_err());

        let l1 = Cli::try_parse_from(["starfane", "tmux", "backups", "--all-hosts"]).unwrap();
        assert!(matches!(
            l1.command,
            Cmd::Tmux {
                cmd: TmuxCmd::Backups {
                    host: None,
                    all_hosts: true,
                }
            }
        ));
    }

    #[test]
    fn host_backup_readiness_and_restore_mode_tags_format_cleanly() {
        let rep: AllHostsBackupReport = serde_json::from_value(serde_json::json!({
            "saved_count": 1,
            "failed_count": 0,
            "hosts": [{
                "host_id": "local",
                "display_name": "办公 Mac",
                "online": true,
                "working_count": 1,
                "non_resumable_sessions": ["work:shell-1"],
                "saved": true,
                "latest_path": "/tmp/latest.json",
                "session_count": 2,
                "window_count": 3,
                "pane_count": 4,
                "resumable_agent_count": 3,
                "suspended_agent_count": 2,
                "active_agent_count": 1,
                "non_resumable_agent_count": 1,
                "zellij_session_count": 0
            }]
        }))
        .unwrap();
        let lines = format_all_hosts_backup_lines(&rep);
        assert!(lines
            .iter()
            .any(|l| l.contains("✅ 可恢复 3（休眠 2 / 活跃 1）")));
        assert!(lines.iter().any(|l| l.contains("1 个会话正在运行中")));
        assert!(lines
            .iter()
            .any(|l| l.contains("1 个会话缺少 resume_id") && l.contains("work:shell-1")));

        let restore_rep = starfane_tmux::RestoreReport {
            dry_run: true,
            snapshot_path: Some(PathBuf::from("/tmp/latest.json")),
            restored_sessions: vec!["main".into()],
            resumed_agents: vec![
                starfane_tmux::ResumedAgentInfo {
                    session_name: "main".into(),
                    window_name: "cl".into(),
                    pane_id: Some("%1".into()),
                    agent: AgentKind::Claude,
                    resume_id: "r1".into(),
                    command: "claude --resume r1".into(),
                    restored_suspended: true,
                },
                starfane_tmux::ResumedAgentInfo {
                    session_name: "main".into(),
                    window_name: "cx".into(),
                    pane_id: Some("%2".into()),
                    agent: AgentKind::Codex,
                    resume_id: "r2".into(),
                    command: "codex resume r2".into(),
                    restored_suspended: false,
                },
            ],
            ..Default::default()
        };
        let rep_lines = format_restore_report_lines(&restore_rep);
        assert!(rep_lines
            .iter()
            .any(|l| l.contains("(claude) [suspended] -> claude --resume r1")));
        assert!(rep_lines
            .iter()
            .any(|l| l.contains("(codex) [active] -> codex resume r2")));
    }
}
