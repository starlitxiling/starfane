#!/usr/bin/env node
// Starfane zero-install remote DeepSeek Harness (dsh) ACP interactive bridge.
// Auto-staged to ~/.cache/starfane/dsh-bridge-*.mjs on SSH hosts without a `starfane` CLI binary.
// Zero external dependencies; runs on Node.js >= 18 (including DSH's own bundled Node runtime).

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';

const DEFAULT_MACOS_DSH = '/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh';

function parseArgs(argv) {
  const opts = {
    bin: '',
    cwd: '',
    resume: '',
    model: '',
    effort: '',
    name: '',
    permissionMode: '',
    bypass: false,
    prompt: '',
  };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    const next = () => (i + 1 < argv.length ? argv[++i] : '');
    if (a === '--bin') opts.bin = next();
    else if (a.startsWith('--bin=')) opts.bin = a.slice(6);
    else if (a === '--cwd') opts.cwd = next();
    else if (a.startsWith('--cwd=')) opts.cwd = a.slice(6);
    else if (a === '--resume') opts.resume = next();
    else if (a.startsWith('--resume=')) opts.resume = a.slice(9);
    else if (a === '--model') opts.model = next();
    else if (a.startsWith('--model=')) opts.model = a.slice(8);
    else if (a === '--effort') opts.effort = next();
    else if (a.startsWith('--effort=')) opts.effort = a.slice(9);
    else if (a === '--name') opts.name = next();
    else if (a.startsWith('--name=')) opts.name = a.slice(7);
    else if (a === '--permission-mode') opts.permissionMode = next();
    else if (a.startsWith('--permission-mode=')) opts.permissionMode = a.slice(18);
    else if (a === '--dangerously-skip-permissions') opts.bypass = true;
    else if (a === '-i' || a === '--prompt') opts.prompt = next();
    else if (a.startsWith('--prompt=')) opts.prompt = a.slice(9);
    else if (a === '--socket') next(); // ignored in standalone bridge
  }
  return opts;
}

function normalizePermissionMode(raw, bypass) {
  const s = String(raw || '').trim().toLowerCase();
  if (s === 'read-only' || s === 'read_only' || s === 'readonly' || s === 'ro') return 'read-only';
  if (s === 'workspace-write' || s === 'workspace_write' || s === 'workspace') return 'workspace-write';
  if (s === 'danger-full-access' || s === 'danger_full_access' || s === 'full-access' || s === 'full' || s === 'bypass') {
    return 'danger-full-access';
  }
  return bypass ? 'danger-full-access' : 'workspace-write';
}

function normalizeEffort(raw) {
  const s = String(raw || '').trim().toLowerCase();
  if (s === 'off' || s === 'none') return 'off';
  if (s === 'low') return 'low';
  if (s === 'medium' || s === 'high') return 'high';
  if (s === 'xhigh' || s === 'max' || s === 'ultra' || s === 'persistent') return 'max';
  return null;
}

function resolveDshBinary(explicit) {
  if (explicit && fs.existsSync(explicit)) return explicit;
  if (explicit) return explicit;
  if (fs.existsSync(DEFAULT_MACOS_DSH)) return DEFAULT_MACOS_DSH;
  return 'dsh';
}

function extractModelChoices(configOptions) {
  const out = [];
  const cfg = (configOptions || []).find((c) => c?.id === 'model');
  if (!cfg || !Array.isArray(cfg.options)) return out;
  for (const grp of cfg.options) {
    if (Array.isArray(grp?.options)) {
      for (const item of grp.options) {
        if (typeof item?.value === 'string') {
          out.push({ value: item.value, name: typeof item.name === 'string' ? item.name : item.value });
        }
      }
    } else if (typeof grp?.value === 'string') {
      out.push({ value: grp.value, name: typeof grp.name === 'string' ? grp.name : grp.value });
    }
  }
  return out;
}

function resolveModelOption(configOptions, requested) {
  const q = String(requested || '').trim();
  if (!q) return null;
  const ql = q.toLowerCase();
  const choices = extractModelChoices(configOptions);
  for (const ch of choices) {
    if (ch.value === q || ch.name.toLowerCase() === ql) return ch;
    try {
      const arr = JSON.parse(ch.value);
      if (Array.isArray(arr) && typeof arr[1] === 'string' && arr[1].toLowerCase() === ql) return ch;
    } catch {}
  }
  for (const ch of choices) {
    if (ch.value.toLowerCase().includes(ql) || ch.name.toLowerCase().includes(ql)) return ch;
  }
  return null;
}

function currentModelName(configOptions) {
  const cfg = (configOptions || []).find((c) => c?.id === 'model');
  const cur = cfg?.currentValue;
  if (typeof cur !== 'string') return 'default';
  const hit = extractModelChoices(configOptions).find((c) => c.value === cur);
  if (hit) return hit.name;
  try {
    const arr = JSON.parse(cur);
    if (Array.isArray(arr) && typeof arr[1] === 'string') return arr[1];
  } catch {}
  return cur;
}

function currentEffortName(configOptions) {
  const cfg = (configOptions || []).find((c) => c?.id === 'reasoning_effort');
  return typeof cfg?.currentValue === 'string' ? cfg.currentValue : 'default';
}

function summarizeRawInput(raw) {
  if (!raw || typeof raw !== 'object') return '';
  for (const k of ['command', 'cmd', 'path', 'file_path', 'pattern', 'query', 'url']) {
    if (typeof raw[k] === 'string' && raw[k].trim()) {
      return raw[k].trim().replace(/\s+/g, ' ').slice(0, 120);
    }
  }
  return '';
}

function truncate(s, n) {
  const clean = String(s || '').replace(/\s+/g, ' ').trim();
  return clean.length > n ? `${clean.slice(0, n)}…` : clean;
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const permissionMode = normalizePermissionMode(opts.permissionMode, opts.bypass);
  const dshBin = resolveDshBinary(opts.bin);
  const rawCwd = opts.cwd || process.cwd();
  let cwd = rawCwd;
  try {
    cwd = fs.realpathSync(rawCwd);
  } catch {}

  const child = spawn(dshBin, ['--profile', 'acp'], {
    cwd,
    env: { ...process.env, DSH_PERMISSION_MODE: permissionMode },
    stdio: ['pipe', 'pipe', 'pipe'],
  });

  child.on('error', (err) => {
    process.stderr.write(`dsh-bridge: failed to launch \`${dshBin}\` --profile acp: ${err.message}\n`);
    process.exit(1);
  });

  let nextId = 1;
  const pending = new Map();
  let activeTurnHandler = null;
  let configOptions = [];
  let sessionId = '';
  let closed = false;

  const sendJson = (obj) => {
    if (closed || !child.stdin.writable) return;
    child.stdin.write(`${JSON.stringify(obj)}\n`);
  };

  const rpcCall = (method, params) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    sendJson({ jsonrpc: '2.0', id, method, params });
  });

  const rpcNotify = (method, params) => {
    sendJson({ jsonrpc: '2.0', method, params });
  };

  const rpcReply = (id, result) => {
    sendJson({ jsonrpc: '2.0', id, result });
  };

  const outRl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
  outRl.on('line', (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    let msg;
    try {
      msg = JSON.parse(trimmed);
    } catch {
      return;
    }
    if (typeof msg.method === 'string') {
      if (msg.id !== undefined) {
        if (activeTurnHandler) activeTurnHandler.onRequest(msg.id, msg.method, msg.params || {});
      } else if (msg.method === 'session/update' && msg.params?.update?.sessionUpdate === 'config_option_update') {
        if (Array.isArray(msg.params.update.configOptions)) {
          configOptions = msg.params.update.configOptions;
        }
      } else if (activeTurnHandler) {
        activeTurnHandler.onNotification(msg.method, msg.params || {});
      }
      return;
    }
    if (typeof msg.id === 'number' && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) {
        const detail = msg.error?.data?.details || msg.error?.message || 'unknown ACP error';
        reject(new Error(String(detail)));
      } else {
        resolve(msg.result ?? null);
      }
    }
  });

  const errRl = readline.createInterface({ input: child.stderr, crlfDelay: Infinity });
  errRl.on('line', (line) => {
    const t = line.trim();
    if (!t || (t.startsWith('[') && !t.toLowerCase().includes('error'))) return;
    process.stderr.write(`[dsh] ${t}\n`);
  });

  child.on('exit', (code) => {
    closed = true;
    for (const [, p] of pending) p.reject(new Error(`dsh ACP exited (code=${code})`));
    pending.clear();
    if (activeTurnHandler) activeTurnHandler.onClose(code);
  });

  try {
    await rpcCall('initialize', {
      protocolVersion: 1,
      clientCapabilities: {},
      clientInfo: { name: 'starfane-dsh-bridge', version: '1' },
    });
  } catch (e) {
    process.stderr.write(`dsh-bridge: initialize failed: ${e.message}\n`);
    child.kill();
    process.exit(1);
  }

  let sessVal;
  try {
    sessVal = opts.resume
      ? await rpcCall('session/resume', { sessionId: opts.resume, cwd, mcpServers: [] })
      : await rpcCall('session/new', { cwd, mcpServers: [] });
  } catch (e) {
    process.stderr.write(`dsh-bridge: session setup failed: ${e.message}\n`);
    child.kill();
    process.exit(1);
  }

  sessionId = (typeof sessVal?.sessionId === 'string' && sessVal.sessionId.trim()) || opts.resume;
  if (!sessionId) {
    process.stderr.write('dsh-bridge: missing sessionId in ACP response\n');
    child.kill();
    process.exit(1);
  }
  configOptions = Array.isArray(sessVal?.configOptions) ? sessVal.configOptions : [];

  if (opts.model) {
    const ch = resolveModelOption(configOptions, opts.model);
    if (ch) {
      try {
        const upd = await rpcCall('session/set_config_option', {
          sessionId,
          configId: 'model',
          value: ch.value,
        });
        if (Array.isArray(upd?.configOptions)) configOptions = upd.configOptions;
      } catch {}
    }
  }
  if (opts.effort) {
    const eff = normalizeEffort(opts.effort);
    if (eff) {
      try {
        const upd = await rpcCall('session/set_config_option', {
          sessionId,
          configId: 'reasoning_effort',
          value: eff,
        });
        if (Array.isArray(upd?.configOptions)) configOptions = upd.configOptions;
      } catch {}
    }
  }

  const modelLbl = currentModelName(configOptions);
  const effortLbl = currentEffortName(configOptions);
  const tmuxPane = (process.env.TMUX_PANE || '').trim();
  if (/^%\d+$/.test(tmuxPane) && sessionId) {
    try {
      const p = spawn('tmux', ['set-option', '-p', '-t', tmuxPane, '@starfane_dsh_session', sessionId], {
        stdio: 'ignore',
      });
      p.on('error', () => {});
    } catch {}
  }
  process.stdout.write(`\n[deepseek-harness] session=${sessionId} model=${modelLbl} effort=${effortLbl} cwd=${cwd}\n`);
  process.stdout.write(`[deepseek-harness] permissions=${permissionMode} | commands: /model <id>, /effort <off|low|high|max>, /exit\n`);

  // Stdin queue with 35ms paste burst coalescing + permission reply hook.
  const lineQueue = [];
  let lineWaiter = null;
  let permWaiter = null;
  let pasteBuf = [];
  let pasteTimer = null;
  let stdinClosed = false;

  const flushPaste = () => {
    pasteTimer = null;
    if (!pasteBuf.length) return;
    const text = pasteBuf.join('\n');
    pasteBuf = [];
    if (lineWaiter) {
      const w = lineWaiter;
      lineWaiter = null;
      w(text);
    } else {
      lineQueue.push(text);
    }
  };

  const isSlashLine = (line) => {
    const t = line.trim();
    return t === ':q' || /^\/(model|effort|help|exit|quit)(\s|$)/.test(t);
  };

  const inRl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  inRl.on('line', (line) => {
    if (permWaiter) {
      const w = permWaiter;
      permWaiter = null;
      const ans = line.trim().toLowerCase();
      w(['y', 'yes', '1', 'allow'].includes(ans));
      return;
    }
    if (isSlashLine(line)) {
      if (pasteTimer) {
        clearTimeout(pasteTimer);
        flushPaste();
      }
      pasteBuf.push(line);
      flushPaste();
      return;
    }
    pasteBuf.push(line);
    if (pasteTimer) clearTimeout(pasteTimer);
    pasteTimer = setTimeout(flushPaste, 35);
  });
  inRl.on('close', () => {
    if (pasteTimer) {
      clearTimeout(pasteTimer);
      flushPaste();
    }
    stdinClosed = true;
    if (permWaiter) {
      const w = permWaiter;
      permWaiter = null;
      w(false);
    }
    if (lineWaiter) {
      const w = lineWaiter;
      lineWaiter = null;
      w(null);
    }
  });

  const nextInputLine = () => new Promise((resolve) => {
    if (lineQueue.length) {
      resolve(lineQueue.shift());
      return;
    }
    if (stdinClosed || closed) {
      resolve(null);
      return;
    }
    lineWaiter = resolve;
  });

  let inTurn = false;
  process.on('SIGINT', () => {
    if (inTurn) {
      process.stderr.write('\n^C [cancelling turn]\n');
      rpcNotify('session/cancel', { sessionId });
    } else {
      process.stdout.write('\n');
      child.kill();
      process.exit(0);
    }
  });

  let queuedPrompt = opts.prompt.trim() || null;
  if (!queuedPrompt) process.stdout.write('\n❯ ');

  while (!closed) {
    const input = queuedPrompt !== null ? queuedPrompt : await nextInputLine();
    queuedPrompt = null;
    if (input === null) break;

    const trimmed = input.trim();
    if (!trimmed) {
      process.stdout.write('❯ ');
      continue;
    }
    if (trimmed === '/exit' || trimmed === '/quit' || trimmed === ':q') break;
    if (trimmed === '/help') {
      process.stdout.write('[deepseek-harness] commands: /model <id>, /effort <off|low|high|max>, /exit\n❯ ');
      continue;
    }
    if (trimmed.startsWith('/model ')) {
      const arg = trimmed.slice(7).trim();
      const ch = resolveModelOption(configOptions, arg);
      if (ch) {
        try {
          const upd = await rpcCall('session/set_config_option', {
            sessionId,
            configId: 'model',
            value: ch.value,
          });
          if (Array.isArray(upd?.configOptions)) configOptions = upd.configOptions;
          process.stdout.write(`[deepseek-harness] switched model -> ${ch.name}\n`);
        } catch (e) {
          process.stderr.write(`[deepseek-harness] model change failed: ${e.message}\n`);
        }
      } else {
        process.stderr.write(`[deepseek-harness] unknown model option: ${arg}\n`);
      }
      process.stdout.write('❯ ');
      continue;
    }
    if (trimmed.startsWith('/effort ')) {
      const arg = trimmed.slice(8).trim();
      const eff = normalizeEffort(arg);
      if (eff) {
        try {
          const upd = await rpcCall('session/set_config_option', {
            sessionId,
            configId: 'reasoning_effort',
            value: eff,
          });
          if (Array.isArray(upd?.configOptions)) configOptions = upd.configOptions;
          process.stdout.write(`[deepseek-harness] switched reasoning_effort -> ${eff}\n`);
        } catch (e) {
          process.stderr.write(`[deepseek-harness] effort change failed: ${e.message}\n`);
        }
      } else {
        process.stderr.write(`[deepseek-harness] unknown effort \`${arg}\` (expected off|low|high|max)\n`);
      }
      process.stdout.write('❯ ');
      continue;
    }

    inTurn = true;
    let inThought = false;
    let inText = false;

    activeTurnHandler = {
      onNotification(method, params) {
        if (method !== 'session/update') return;
        const upd = params?.update;
        if (!upd) return;
        const kind = upd.sessionUpdate;
        if (kind === 'agent_thought_chunk') {
          const t = upd?.content?.text;
          if (typeof t === 'string') {
            if (!inThought) {
              if (inText) {
                process.stdout.write('\n');
                inText = false;
              }
              process.stdout.write('\n[thought] ');
              inThought = true;
            }
            process.stdout.write(t);
          }
        } else if (kind === 'agent_message_chunk') {
          const t = upd?.content?.text;
          if (typeof t === 'string') {
            if (inThought) {
              process.stdout.write('\n');
              inThought = false;
            }
            if (!inText) {
              process.stdout.write('\n● ');
              inText = true;
            }
            process.stdout.write(t);
          }
        } else if (kind === 'tool_call') {
          if (inThought || inText) {
            process.stdout.write('\n');
            inThought = false;
            inText = false;
          }
          const title = typeof upd.title === 'string' ? upd.title : 'tool';
          const summary = summarizeRawInput(upd.rawInput);
          process.stdout.write(summary ? `● ${title}(${summary})\n` : `● ${title}\n`);
        } else if (kind === 'tool_call_update') {
          const status = typeof upd.status === 'string' ? upd.status : 'completed';
          const rawPreview = upd?.content?.[0]?.content?.text;
          const preview = typeof rawPreview === 'string' ? truncate(rawPreview, 120) : '';
          process.stdout.write(preview ? `  ⎿ [${status}] ${preview}\n` : `  ⎿ ${status}\n`);
        }
      },
      async onRequest(id, method, params) {
        if (method !== 'session/request_permission') return;
        const options = Array.isArray(params?.options) ? params.options : [];
        const allowOpt = options.find((o) => o?.kind === 'allow_once')?.optionId || 'allow-once';
        const rejectOpt = options.find((o) => o?.kind === 'reject_once')?.optionId || 'reject-once';
        let allow = permissionMode === 'danger-full-access';
        if (!allow) {
          const callId = params?.toolCall?.toolCallId || 'tool';
          process.stdout.write(`\n[permission] Allow ${callId}? [y/N]: `);
          allow = await new Promise((res) => { permWaiter = res; });
        }
        rpcReply(id, { outcome: { outcome: 'selected', optionId: allow ? allowOpt : rejectOpt } });
      },
      onClose() {},
    };

    try {
      await rpcCall('session/prompt', {
        sessionId,
        prompt: [{ type: 'text', text: input }],
      });
    } catch (e) {
      process.stderr.write(`\n[dsh] turn error: ${e.message}\n`);
    }
    activeTurnHandler = null;
    inTurn = false;
    if (inThought || inText) process.stdout.write('\n');
    if (!closed) process.stdout.write('\n❯ ');
  }

  child.kill();
  inRl.close();
  process.exit(0);
}

main().catch((e) => {
  process.stderr.write(`dsh-bridge: fatal: ${e?.message || e}\n`);
  process.exit(1);
});
