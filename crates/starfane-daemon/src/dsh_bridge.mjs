#!/usr/bin/env node
// Starfane zero-install remote DeepSeek Harness (dsh) ACP interactive bridge.
// Auto-staged to ~/.cache/starfane/dsh-bridge-*.mjs on SSH hosts without a `starfane` CLI binary.
// Zero external dependencies; runs on Node.js >= 18 (including DSH's own bundled Node runtime).

import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import { StringDecoder } from 'node:string_decoder';
import { fileURLToPath } from 'node:url';

const DEFAULT_MACOS_DSH = '/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh';
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
const MAX_IMAGES_PER_PROMPT = 8;
const NON_TTY_PASTE_COALESCE_MS = 450;
const ESC_DISAMBIGUATE_MS = 25;
const IDLE_CTRL_C_EXIT_WINDOW_MS = 2000;
const SPINNER_TICK_MS = 240;
const DESKTOP_LOCK_IDLE_QUIET_MS = 15000;
const SPINNER_FRAMES = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const PASTE_START = '\x1b[200~';
const PASTE_END = '\x1b[201~';

export function parseArgs(argv) {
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
    else if (a === '--dangerously-skip-permissions' || a === '--auto-approve') opts.bypass = true;
    else if (a === '-i' || a === '--prompt') opts.prompt = next();
    else if (a.startsWith('--prompt=')) opts.prompt = a.slice(9);
    else if (a === '--socket') next(); // ignored in standalone bridge
  }
  return opts;
}

export function normalizePermissionMode(raw, bypass) {
  const s = String(raw || '').trim().toLowerCase();
  if (s === 'read-only' || s === 'read_only' || s === 'readonly' || s === 'view-only' || s === 'ro') return 'read-only';
  if (s === 'workspace-write' || s === 'workspace_write' || s === 'workspace' || s === 'default' || s === 'standard') {
    return 'workspace-write';
  }
  if (s === 'danger-full-access' || s === 'danger_full_access' || s === 'full-access' || s === 'full_access' || s === 'full' || s === 'bypass') {
    return 'danger-full-access';
  }
  return bypass ? 'danger-full-access' : 'workspace-write';
}

export function normalizeEffort(raw) {
  const s = String(raw || '').trim().toLowerCase();
  if (s === 'off' || s === 'none') return 'off';
  if (s === 'low') return 'low';
  if (s === 'medium' || s === 'high') return 'high';
  if (s === 'xhigh' || s === 'x-high' || s === 'max' || s === 'ultra' || s === 'persistent') return 'max';
  return null;
}

function resolveDshBinary(explicit) {
  if (explicit && fs.existsSync(explicit)) return explicit;
  if (explicit) return explicit;
  if (fs.existsSync(DEFAULT_MACOS_DSH)) return DEFAULT_MACOS_DSH;
  return 'dsh';
}

export function encodeDshWorkspaceSlug(cwdPath) {
  const trimmed = String(cwdPath || '').replace(/\/+$/, '');
  const body = trimmed.replace(/^\/+/, '').replace(/\//g, '-');
  return `--${body}--`;
}

export function classifyDesktopLockHolders(holderPids, psOutput, activeZstdWrite = false) {
  if (!Array.isArray(holderPids) || holderPids.length === 0) {
    return { action: 'no_holders', killPids: [] };
  }
  const procMap = new Map();
  const childrenMap = new Map();
  for (const rawLine of String(psOutput || '').split('\n')) {
    const m = rawLine.trim().match(/^(\d+)\s+(\d+)\s+(.*)$/);
    if (!m) continue;
    const pid = Number(m[1]);
    const ppid = Number(m[2]);
    const cmd = m[3] || '';
    procMap.set(pid, { ppid, cmd });
    if (!childrenMap.has(ppid)) childrenMap.set(ppid, []);
    childrenMap.get(ppid).push({ pid, cmd });
  }

  const killPids = [];
  for (const rawPid of holderPids) {
    const pid = Number(rawPid);
    const info = procMap.get(pid);
    if (!info) return { action: 'non_desktop', pid };
    const { ppid, cmd } = info;
    const isCliOrAcp = cmd.includes('--profile acp')
      || cmd.includes('--profile=acp')
      || cmd.includes('dsh-session')
      || cmd.includes('dsh-bridge');
    const isDesktop = !isCliOrAcp && (cmd.includes('DeepSeek Harness.app') || cmd.includes('dsh-desktop-host'));
    if (!isDesktop) return { action: 'non_desktop', pid };

    const kids = childrenMap.get(pid) || [];
    if (kids.some((k) => !k.cmd.includes('DeepSeek Harness Helper'))) {
      return { action: 'busy_desktop', pid, reason: 'Desktop has active child tool/command processes' };
    }
    if (activeZstdWrite) {
      return { action: 'busy_desktop', pid, reason: 'Desktop modified a locked session archive within the last 15s' };
    }
    if (ppid > 1) {
      const pInfo = procMap.get(ppid);
      if (pInfo?.cmd?.includes('DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness') && !killPids.includes(ppid)) {
        killPids.push(ppid);
      }
    }
    if (!killPids.includes(pid)) killPids.push(pid);
  }
  return { action: 'release', killPids };
}

function findDshSessionLockPath(cwdPath, sid) {
  if (!sid || sid.includes('/') || sid.includes('\\') || sid.includes('..')) return null;
  const sessionsRoot = path.join(os.homedir(), '.dsh', 'sessions');
  const direct = path.join(sessionsRoot, encodeDshWorkspaceSlug(cwdPath), sid, 'session.lock');
  if (fs.existsSync(direct)) return direct;
  try {
    for (const ent of fs.readdirSync(sessionsRoot, { withFileTypes: true })) {
      if (!ent.isDirectory()) continue;
      const cand = path.join(sessionsRoot, ent.name, sid, 'session.lock');
      if (fs.existsSync(cand)) return cand;
    }
  } catch {}
  return null;
}

function parseLsofPids(stdout) {
  const myPid = process.pid;
  const out = [];
  for (const line of String(stdout || '').split('\n')) {
    if (line.startsWith('p')) {
      const pid = Number(line.slice(1).trim());
      if (Number.isInteger(pid) && pid > 1 && pid !== myPid && !out.includes(pid)) {
        out.push(pid);
      }
    }
  }
  return out;
}

function readLsofHolderPids(lockPath) {
  try {
    const out = execFileSync('lsof', ['-F', 'p', '--', lockPath], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 3000,
    });
    return parseLsofPids(out);
  } catch (e) {
    if (typeof e?.stdout === 'string') return parseLsofPids(e.stdout);
    return [];
  }
}

async function tryReleaseIdleDesktopSessionLock(sid, cwdPath) {
  if (process.platform === 'win32') return { released: false };
  const lockPath = findDshSessionLockPath(cwdPath, sid);
  if (!lockPath) return { released: false };
  const holderPids = readLsofHolderPids(lockPath);
  if (!holderPids.length) return { released: true };

  let activeZstdWrite = false;
  try {
    const filesOut = execFileSync('lsof', ['-a', '-p', holderPids.join(','), '-Fn'], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 3000,
    });
    const now = Date.now();
    for (const line of filesOut.split('\n')) {
      if (!line.startsWith('n') || !line.endsWith('/session.lock')) continue;
      const zstdCand = path.join(path.dirname(line.slice(1)), 'session.v4.jsonl.zstd');
      try {
        const st = fs.statSync(zstdCand);
        if (now - st.mtimeMs < DESKTOP_LOCK_IDLE_QUIET_MS) {
          activeZstdWrite = true;
          break;
        }
      } catch {}
    }
  } catch {}

  let psOut = '';
  try {
    psOut = execFileSync('ps', ['-axo', 'pid=,ppid=,command='], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'ignore'],
      timeout: 3000,
    });
  } catch (e) {
    return { released: false, reason: `failed to inspect process table: ${e.message}` };
  }

  const decision = classifyDesktopLockHolders(holderPids, psOut, activeZstdWrite);
  if (decision.action === 'no_holders') return { released: true };
  if (decision.action === 'non_desktop') {
    return {
      released: false,
      reason: `session \`${sid}\` is currently owned by another active CLI/ACP process (pid ${decision.pid})`,
    };
  }
  if (decision.action === 'busy_desktop') {
    return {
      released: false,
      reason: `session \`${sid}\` is locked by DeepSeek Harness Desktop (pid ${decision.pid}: ${decision.reason})`,
    };
  }

  process.stderr.write(
    `[deepseek-harness] releasing idle DeepSeek Harness.app session.lock for ${sid} (pids=${decision.killPids.join(',')})...\n`,
  );
  for (const kpid of decision.killPids) {
    try { process.kill(kpid, 'SIGTERM'); } catch {}
  }
  for (let step = 0; step < 25; step += 1) {
    await new Promise((r) => setTimeout(r, 200));
    if (readLsofHolderPids(lockPath).length === 0) {
      return { released: true };
    }
    if (step === 8) {
      for (const hpid of holderPids) {
        try { process.kill(hpid, 'SIGTERM'); } catch {}
      }
    }
  }
  return { released: false, reason: `timed out waiting for idle DeepSeek Harness.app to release ${lockPath}` };
}

function parseChoiceProviderAndModel(rawValue, fallbackGroup) {
  if (typeof rawValue === 'string') {
    try {
      const arr = JSON.parse(rawValue);
      if (Array.isArray(arr) && arr.length >= 2 && typeof arr[0] === 'string' && typeof arr[1] === 'string') {
        return { provider: arr[0], modelId: arr[1] };
      }
    } catch {}
    const slashIdx = rawValue.indexOf('/');
    if (slashIdx > 0 && slashIdx + 1 < rawValue.length && !rawValue.startsWith('[')) {
      return {
        provider: fallbackGroup || rawValue.slice(0, slashIdx),
        modelId: fallbackGroup ? rawValue : rawValue.slice(slashIdx + 1),
      };
    }
  }
  return { provider: fallbackGroup || '', modelId: typeof rawValue === 'string' ? rawValue : '' };
}

export function extractModelChoices(configOptions) {
  const out = [];
  const cfg = (configOptions || []).find((c) => c?.id === 'model');
  if (!cfg || !Array.isArray(cfg.options)) return out;
  for (const grp of cfg.options) {
    const groupName = typeof grp?.group === 'string'
      ? grp.group
      : (typeof grp?.id === 'string' ? grp.id : (typeof grp?.name === 'string' && Array.isArray(grp?.options) ? grp.name : ''));
    if (Array.isArray(grp?.options)) {
      for (const item of grp.options) {
        if (typeof item?.value === 'string') {
          const { provider, modelId } = parseChoiceProviderAndModel(item.value, groupName);
          out.push({
            value: item.value,
            name: typeof item.name === 'string' ? item.name : (modelId || item.value),
            provider,
            modelId,
          });
        }
      }
    } else if (typeof grp?.value === 'string') {
      const { provider, modelId } = parseChoiceProviderAndModel(grp.value, groupName);
      out.push({
        value: grp.value,
        name: typeof grp.name === 'string' ? grp.name : (modelId || grp.value),
        provider,
        modelId,
      });
    }
  }
  return out;
}

export function resolveModelOption(configOptions, requested) {
  const q = String(requested || '').trim();
  if (!q) return null;
  const ql = q.toLowerCase();
  const choices = extractModelChoices(configOptions);
  if (!choices.length) return null;

  const modelCfg = (configOptions || []).find((c) => c?.id === 'model');
  const curParsed = parseChoiceProviderAndModel(modelCfg?.currentValue, '');
  const curProviderLower = (curParsed.provider || '').toLowerCase();

  // 1. Exact value match
  for (const ch of choices) {
    if (ch.value === q) return ch;
  }

  // 2. Explicit `<provider>/<model>` resolution when query contains `/`
  const slashIdx = q.indexOf('/');
  if (slashIdx > 0 && slashIdx + 1 < q.length) {
    const reqProv = ql.slice(0, slashIdx).trim();
    const reqMod = ql.slice(slashIdx + 1).trim();
    for (const ch of choices) {
      if (ch.provider && ch.provider.toLowerCase() === reqProv) {
        if (ch.modelId.toLowerCase() === reqMod || ch.name.toLowerCase() === reqMod) {
          return ch;
        }
      }
    }
    for (const ch of choices) {
      if (ch.provider && ch.provider.toLowerCase() === reqProv) {
        if (ch.modelId.toLowerCase().includes(reqMod) || ch.name.toLowerCase().includes(reqMod)) {
          return ch;
        }
      }
    }
  }

  // 3. Exact bare `<model>` or display name match (preferring active provider on collision)
  const exactHits = choices.filter(
    (ch) => ch.modelId.toLowerCase() === ql || ch.name.toLowerCase() === ql,
  );
  if (exactHits.length) {
    const sameProv = exactHits.find((ch) => curProviderLower && ch.provider.toLowerCase() === curProviderLower);
    return sameProv || exactHits[0];
  }

  // 4. Fuzzy substring match across `<provider>/<model>`, modelId, name, and value
  for (const ch of choices) {
    const qualified = ch.provider ? `${ch.provider}/${ch.modelId}`.toLowerCase() : '';
    if (
      (qualified && qualified.includes(ql))
      || ch.modelId.toLowerCase().includes(ql)
      || ch.name.toLowerCase().includes(ql)
      || ch.value.toLowerCase().includes(ql)
    ) {
      return ch;
    }
  }
  return null;
}

function currentModelValue(configOptions) {
  const cfg = (configOptions || []).find((c) => c?.id === 'model');
  return typeof cfg?.currentValue === 'string' ? cfg.currentValue : '';
}

function currentModelName(configOptions) {
  const cur = currentModelValue(configOptions);
  if (!cur) return 'default';
  const choices = extractModelChoices(configOptions);
  const hit = choices.find((c) => c.value === cur);
  if (hit) {
    const hasCollision = hit.provider && choices.some(
      (other) => other.value !== hit.value && other.modelId.toLowerCase() === hit.modelId.toLowerCase(),
    );
    return hasCollision ? `${hit.provider}/${hit.name}` : hit.name;
  }
  const parsed = parseChoiceProviderAndModel(cur, '');
  return parsed.modelId || cur;
}

function currentEffortName(configOptions) {
  const cfg = (configOptions || []).find((c) => c?.id === 'reasoning_effort');
  return typeof cfg?.currentValue === 'string' ? cfg.currentValue : 'default';
}

export function summarizeRawInput(raw) {
  if (!raw) return '';
  if (typeof raw === 'string') {
    return raw.trim().replace(/\s+/g, ' ').slice(0, 120);
  }
  if (typeof raw !== 'object') return '';
  for (const k of ['command', 'cmd', 'file_path', 'path', 'pattern', 'query', 'url']) {
    if (typeof raw[k] === 'string' && raw[k].trim()) {
      return raw[k].trim().replace(/\s+/g, ' ').slice(0, 120);
    }
  }
  try {
    const s = JSON.stringify(raw);
    if (s && s !== '{}') return truncate(s, 120);
  } catch {}
  return '';
}

function truncate(s, n) {
  const clean = String(s || '').replace(/\s+/g, ' ').trim();
  return clean.length > n ? `${clean.slice(0, n)}…` : clean;
}

export function isSlashLine(line) {
  const t = String(line || '').trim();
  return t === ':q' || /^\/(model|effort|help|status|new|clear|exit|quit)(\s|$)/.test(t);
}

export function detectImageMimeMagic(buf) {
  if (!Buffer.isBuffer(buf) || buf.length < 4) return null;
  if (
    buf.length >= 8
    && buf[0] === 0x89 && buf[1] === 0x50 && buf[2] === 0x4e && buf[3] === 0x47
    && buf[4] === 0x0d && buf[5] === 0x0a && buf[6] === 0x1a && buf[7] === 0x0a
  ) {
    return 'image/png';
  }
  if (buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff) {
    return 'image/jpeg';
  }
  if (buf.length >= 6) {
    const hdr = buf.subarray(0, 6).toString('ascii');
    if (hdr === 'GIF87a' || hdr === 'GIF89a') return 'image/gif';
  }
  if (
    buf.length >= 12
    && buf.subarray(0, 4).toString('ascii') === 'RIFF'
    && buf.subarray(8, 12).toString('ascii') === 'WEBP'
  ) {
    return 'image/webp';
  }
  return null;
}

function hasImageExtension(p) {
  return /\.(png|jpe?g|webp|gif)$/i.test(p);
}

function expandCandidatePath(rawPath, cwd) {
  let p = String(rawPath || '').trim();
  if (!p) return null;
  if (p === '~') p = os.homedir();
  else if (p.startsWith('~/')) p = path.join(os.homedir(), p.slice(2));
  else if (!path.isAbsolute(p)) p = path.resolve(cwd || process.cwd(), p);
  return p;
}

export function extractLocalImageCandidates(text) {
  const src = String(text || '');
  const rawCandidates = [];

  // 1. `[图片: /path/to/img.png]` or `[Image: /path/to/img.png]` (supports spaces inside path)
  const bracketRe = /\[(?:图片|Image)\s*:\s*([^\]]+)\]/gi;
  let m;
  while ((m = bracketRe.exec(src)) !== null) {
    if (m[1]?.trim()) rawCandidates.push(m[1].trim());
  }

  // 2. Quoted image paths (`'/path/with space/a.png'` or `"/path/a.jpg"`)
  const quotedRe = /(['"])((?:~\/|\.\.?\/|\/)[^'"]+\.(?:png|jpe?g|webp|gif))\1/gi;
  while ((m = quotedRe.exec(src)) !== null) {
    if (m[2]?.trim()) rawCandidates.push(m[2].trim());
  }

  // 3. Unquoted paths (including after fullwidth punctuation `附图片：/path/img.png，...`)
  const unquotedRe = /((?:~\/|\.\.?\/|\/)[^\s[\]()<>'"，；：。！？、）】]+\.(?:png|jpe?g|webp|gif))/gi;
  while ((m = unquotedRe.exec(src)) !== null) {
    if (m[1]?.trim()) rawCandidates.push(m[1].trim());
  }

  return rawCandidates;
}

export const DSH_ACP_VISION_PATCH_YAML = [
  '# Auto-generated by Starfane: fixes @deepseek-ai/dsh-acp-app stale `deepseek-v4-flash`',
  '# default so `initialize` truthfully advertises native multimodal `promptCapabilities.image: true`.',
  '- id: acp',
  '  config:',
  '    provider: deepseek-official',
  '    model: deepseek-flash',
  '',
].join('\n');

export function hasExplicitAcpIdPatch(yamlText) {
  return /^\s*-\s*id:\s*['"]?acp['"]?\s*(?:#.*)?$/m.test(String(yamlText || ''));
}

function ensureDshAcpVisionPatch(homeDir = os.homedir()) {
  try {
    const userAcpPatch = path.join(homeDir, '.dsh', 'profiles', 'acp', 'cordis.patch.yml');
    if (fs.existsSync(userAcpPatch)) {
      const raw = fs.readFileSync(userAcpPatch, 'utf8');
      if (hasExplicitAcpIdPatch(raw)) return null;
    }
    const cacheDir = path.join(homeDir, '.cache', 'starfane');
    fs.mkdirSync(cacheDir, { recursive: true });
    const patchPath = path.join(cacheDir, 'dsh-acp-vision-patch.yml');
    let existing = '';
    try { existing = fs.readFileSync(patchPath, 'utf8'); } catch {}
    if (existing !== DSH_ACP_VISION_PATCH_YAML) {
      const tmp = `${patchPath}.tmp.${process.pid}`;
      fs.writeFileSync(tmp, DSH_ACP_VISION_PATCH_YAML, { mode: 0o600 });
      fs.renameSync(tmp, patchPath);
    }
    return patchPath;
  } catch {
    return null;
  }
}

export function isAcpImageUnsupportedError(errOrMsg) {
  const msg = String(errOrMsg?.message ?? errOrMsg ?? '');
  return /inline image prompts were not advertised|does not declare image input|could not be (?:resolved|verified) for image input|no attachment store is mounted/i.test(msg);
}

export function formatImagePathFallbackPrompt(text, imagePaths) {
  const raw = String(text || '');
  if (!Array.isArray(imagePaths) || !imagePaths.length) return raw;
  return `${raw}\n\n[System note: Current model route does not accept inline vision image blocks; local image file(s) are saved on disk and can be inspected via tools: ${imagePaths.join(', ')}]`;
}

export function buildPromptBlocks(text, cwd, opts = {}) {
  const allowInlineImages = opts?.allowInlineImages !== false;
  const candidates = extractLocalImageCandidates(text);
  const seenCanon = new Set();
  const imageBlocks = [];
  const imagePaths = [];

  for (const rawCand of candidates) {
    if (imagePaths.length >= MAX_IMAGES_PER_PROMPT) break;
    const cleaned = rawCand.replace(/^['"]+|['"]+$/g, '').trim();
    if (!hasImageExtension(cleaned)) continue;
    const resolved = expandCandidatePath(cleaned, cwd);
    if (!resolved) continue;
    let canon = resolved;
    try {
      canon = fs.realpathSync(resolved);
    } catch {
      continue;
    }
    if (seenCanon.has(canon)) continue;
    let st;
    try {
      st = fs.statSync(canon);
    } catch {
      continue;
    }
    if (!st.isFile() || st.size <= 0 || st.size > MAX_IMAGE_BYTES) continue;
    let buf;
    try {
      buf = fs.readFileSync(canon);
    } catch {
      continue;
    }
    const mimeType = detectImageMimeMagic(buf);
    if (!mimeType) continue;
    seenCanon.add(canon);
    imagePaths.push(canon);
    if (allowInlineImages) {
      imageBlocks.push({
        type: 'image',
        data: buf.toString('base64'),
        mimeType,
      });
    }
  }

  if (!allowInlineImages && imagePaths.length > 0) {
    return [{ type: 'text', text: formatImagePathFallbackPrompt(text, imagePaths) }];
  }
  return [...imageBlocks, { type: 'text', text: String(text || '') }];
}

export function resolvePermissionSpec(params, activeToolsMap) {
  const options = Array.isArray(params?.options) ? params.options : [];
  const allowOnceOpt = options.find((o) => o?.kind === 'allow_once')?.optionId
    || options.find((o) => typeof o?.optionId === 'string' && o.optionId.startsWith('allow'))?.optionId
    || 'allow-once';
  const allowAlwaysOpt = options.find((o) => o?.kind === 'allow_always')?.optionId || null;
  const rejectOnceOpt = options.find((o) => o?.kind === 'reject_once')?.optionId
    || options.find((o) => o?.kind === 'reject_always')?.optionId
    || 'reject-once';

  const tc = params?.toolCall || {};
  const callId = typeof tc.toolCallId === 'string' ? tc.toolCallId : '';
  const cached = callId && activeToolsMap ? activeToolsMap.get(callId) : null;
  const rawTitle = (typeof tc.title === 'string' && tc.title.trim())
    || (typeof tc.name === 'string' && tc.name.trim())
    || (cached?.title)
    || (typeof tc.kind === 'string' && tc.kind.trim())
    || callId
    || 'tool';
  const locPath = Array.isArray(tc.locations) && typeof tc.locations[0]?.path === 'string'
    ? tc.locations[0].path.trim()
    : '';
  const rawSummary = summarizeRawInput(tc.rawInput ?? tc.input ?? tc.arguments)
    || locPath
    || (cached?.summary)
    || '';
  const target = rawSummary ? `${rawTitle}(${rawSummary})` : rawTitle;

  const menuOptions = [{ label: 'Yes, allow once', optionId: allowOnceOpt }];
  if (allowAlwaysOpt) {
    menuOptions.push({ label: 'Always allow', optionId: allowAlwaysOpt });
  }
  menuOptions.push({ label: 'No, deny', optionId: rejectOnceOpt });

  return {
    title: rawTitle,
    summary: rawSummary,
    target,
    allowOnceOpt,
    allowAlwaysOpt,
    rejectOnceOpt,
    menuOptions,
  };
}

export function formatPermissionBlock(spec, selectedIdx = 0) {
  const opts = spec.menuOptions;
  const active = Math.max(0, Math.min(selectedIdx, opts.length - 1));
  const lines = [
    '────────────────────────────────────────',
    'Permission',
    `Requesting permission for: ${spec.target}`,
    'Do you want to proceed?',
  ];
  for (let i = 0; i < opts.length; i += 1) {
    const prefix = i === active ? '❯' : ' ';
    lines.push(`${prefix} ${i + 1}. ${opts[i].label}`);
  }
  const maxN = opts.length;
  lines.push(`↑/↓ Navigate · Enter / 1-${maxN} to confirm · Esc to cancel`);
  return lines.join('\n');
}

export function classifyPermissionInput(rawInput, spec, selectedIdx = 0) {
  const t = String(rawInput || '').trim().toLowerCase();
  const opts = spec.menuOptions;
  const hasAlways = Boolean(spec.allowAlwaysOpt);
  if (t === '') {
    const idx = Math.max(0, Math.min(selectedIdx, opts.length - 1));
    return { matched: true, optionId: opts[idx].optionId };
  }
  if (t === '1' || t === 'y' || t === 'yes' || t === 'allow') {
    return { matched: true, optionId: spec.allowOnceOpt };
  }
  if (hasAlways) {
    if (t === '2' || t === 'a' || t === 'always') {
      return { matched: true, optionId: spec.allowAlwaysOpt };
    }
    if (t === '3' || t === 'n' || t === 'no' || t === 'deny' || t === 'reject' || t === 'esc' || t === 'cancel') {
      return { matched: true, optionId: spec.rejectOnceOpt };
    }
  } else {
    if (t === '2' || t === '3' || t === 'n' || t === 'no' || t === 'deny' || t === 'reject' || t === 'esc' || t === 'cancel') {
      return { matched: true, optionId: spec.rejectOnceOpt };
    }
  }
  return { matched: false, optionId: null };
}

function isWideChar(cp) {
  return (
    (cp >= 0x1100 && cp <= 0x115f)
    || (cp >= 0x2e80 && cp <= 0xa4cf && cp !== 0x303f)
    || (cp >= 0xac00 && cp <= 0xd7a3)
    || (cp >= 0xf900 && cp <= 0xfaff)
    || (cp >= 0xfe10 && cp <= 0xfe6f)
    || (cp >= 0xff00 && cp <= 0xff60)
    || (cp >= 0xffe0 && cp <= 0xffe6)
    || (cp >= 0x1f300 && cp <= 0x1faff)
  );
}

/**
 * Streaming raw-TTY escape / bracketed-paste / keystroke state machine.
 * Handles split-chunk `\x1b[200~...\x1b[201~`, 25ms bare-Escape disambiguation,
 * CSI/SS3 arrow keys, Backspace, Ctrl+C, Ctrl+D, and multi-line non-bracketed paste chunks.
 */
export class RawInputController {
  constructor({ onEvent, escTimeoutMs = ESC_DISAMBIGUATE_MS }) {
    this.onEvent = onEvent;
    this.escTimeoutMs = escTimeoutMs;
    this.mode = 'normal'; // 'normal' | 'esc' | 'csi' | 'ss3' | 'osc' | 'paste'
    this.seqBuf = '';
    this.pasteEscBuf = '';
    this.escTimer = null;
    this.decoder = new StringDecoder('utf8');
  }

  clearEscTimer() {
    if (this.escTimer) {
      clearTimeout(this.escTimer);
      this.escTimer = null;
    }
  }

  feedBuffer(buf) {
    const str = typeof buf === 'string' ? buf : this.decoder.write(buf);
    if (str) this.feedString(str);
  }

  feedString(chunk) {
    const chars = Array.from(chunk);
    for (let i = 0; i < chars.length; i += 1) {
      const ch = chars[i];

      if (this.mode === 'paste') {
        if (this.pasteEscBuf.length > 0) {
          const nextCandidate = this.pasteEscBuf + ch;
          if (PASTE_END === nextCandidate) {
            this.pasteEscBuf = '';
            this.mode = 'normal';
            this.onEvent({ type: 'paste_end' });
            continue;
          }
          if (PASTE_END.startsWith(nextCandidate)) {
            this.pasteEscBuf = nextCandidate;
            continue;
          }
          // Not `\x1b[201~`: drop the raw `\x1b` control prefix and emit remaining printable text
          const leftover = nextCandidate.slice(1);
          this.pasteEscBuf = '';
          for (const lc of leftover) {
            this._emitPasteChar(lc, chars, i);
          }
          continue;
        }
        if (ch === '\x1b') {
          this.pasteEscBuf = '\x1b';
          continue;
        }
        if (ch === '\x03') {
          this.pasteEscBuf = '';
          this.mode = 'normal';
          this.onEvent({ type: 'ctrl_c' });
          continue;
        }
        if (ch === '\r' && chars[i + 1] === '\n') {
          i += 1;
          this.onEvent({ type: 'paste_char', char: '\n' });
          continue;
        }
        this._emitPasteChar(ch);
        continue;
      }

      if (this.mode === 'esc') {
        this.clearEscTimer();
        if (ch === '[') {
          this.mode = 'csi';
          this.seqBuf = '';
          continue;
        }
        if (ch === 'O') {
          this.mode = 'ss3';
          this.seqBuf = '';
          continue;
        }
        if (ch === ']') {
          this.mode = 'osc';
          this.seqBuf = '';
          continue;
        }
        this.mode = 'normal';
        if (ch === '\r' || ch === '\n') {
          if (ch === '\r' && chars[i + 1] === '\n') i += 1;
          this.onEvent({ type: 'alt_enter' });
          continue;
        }
        // Unrecognized Alt+<key>: ignore escape prefix rather than leaking raw ESC
        continue;
      }

      if (this.mode === 'csi') {
        this.seqBuf += ch;
        const code = ch.charCodeAt(0);
        if (code >= 0x40 && code <= 0x7e) {
          const full = this.seqBuf;
          this.seqBuf = '';
          if (full === '200~') {
            this.mode = 'paste';
            this.pasteEscBuf = '';
            this.onEvent({ type: 'paste_start' });
          } else if (full === '201~') {
            this.mode = 'normal';
            this.onEvent({ type: 'paste_end' });
          } else {
            this.mode = 'normal';
            if (full === 'A') this.onEvent({ type: 'up' });
            else if (full === 'B') this.onEvent({ type: 'down' });
            else if (full === '3~') this.onEvent({ type: 'backspace' });
          }
        } else if (this.seqBuf.length > 32) {
          this.seqBuf = '';
          this.mode = 'normal';
        }
        continue;
      }

      if (this.mode === 'ss3') {
        this.mode = 'normal';
        if (ch === 'A') this.onEvent({ type: 'up' });
        else if (ch === 'B') this.onEvent({ type: 'down' });
        continue;
      }

      if (this.mode === 'osc') {
        if (ch === '\x07') {
          this.mode = 'normal';
          this.seqBuf = '';
        } else if (this.seqBuf.endsWith('\x1b') && ch === '\\') {
          this.mode = 'normal';
          this.seqBuf = '';
        } else {
          this.seqBuf += ch;
          if (this.seqBuf.length > 256) {
            this.mode = 'normal';
            this.seqBuf = '';
          }
        }
        continue;
      }

      // Normal mode
      if (ch === '\x1b') {
        this.mode = 'esc';
        if (i === chars.length - 1) {
          this.clearEscTimer();
          this.escTimer = setTimeout(() => {
            if (this.mode === 'esc') {
              this.mode = 'normal';
              this.escTimer = null;
              this.onEvent({ type: 'escape' });
            }
          }, this.escTimeoutMs);
        }
        continue;
      }
      if (ch === '\x03') {
        this.onEvent({ type: 'ctrl_c' });
        continue;
      }
      if (ch === '\x04') {
        this.onEvent({ type: 'ctrl_d' });
        continue;
      }
      if (ch === '\x15') {
        this.onEvent({ type: 'ctrl_u' });
        continue;
      }
      if (ch === '\x7f' || ch === '\x08') {
        this.onEvent({ type: 'backspace' });
        continue;
      }
      if (ch === '\r' || ch === '\n') {
        if (ch === '\r' && chars[i + 1] === '\n') i += 1;
        const hasMoreInChunk = i + 1 < chars.length;
        if (hasMoreInChunk && chars.length > 2) {
          // Non-bracketed multi-line paste chunk (e.g. Zellij write-chars): buffer newline
          this.onEvent({ type: 'paste_char', char: '\n' });
        } else {
          this.onEvent({ type: 'enter', singleKey: chars.length <= 2 });
        }
        continue;
      }
      const cp = ch.codePointAt(0) ?? 0;
      if (cp >= 0x20 || ch === '\t') {
        this.onEvent({ type: 'char', char: ch, singleKey: chars.length === 1 });
      }
    }
  }

  _emitPasteChar(ch) {
    if (ch === '\r' || ch === '\n') {
      this.onEvent({ type: 'paste_char', char: '\n' });
    } else {
      const cp = ch.codePointAt(0) ?? 0;
      if (cp >= 0x20 || ch === '\t') {
        this.onEvent({ type: 'paste_char', char: ch });
      }
    }
  }

  close() {
    this.clearEscTimer();
  }
}

function stampTmuxDshSession(sessionId) {
  const tmuxPane = (process.env.TMUX_PANE || '').trim();
  if (/^%\d+$/.test(tmuxPane) && sessionId) {
    try {
      const p = spawn('tmux', ['set-option', '-p', '-t', tmuxPane, '@starfane_dsh_session', sessionId], {
        stdio: 'ignore',
      });
      p.on('error', () => {});
    } catch {}
  }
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

  const isStdinTty = Boolean(process.stdin.isTTY);
  const isStdoutTty = Boolean(process.stdout.isTTY);

  let spinnerVisible = false;
  let spinnerIdx = 0;
  let spinnerTimer = null;
  let spinnerActive = false;

  const clearSpinner = () => {
    if (spinnerTimer) {
      clearInterval(spinnerTimer);
      spinnerTimer = null;
    }
    spinnerActive = false;
    if (spinnerVisible) {
      process.stdout.write('\r\x1b[K');
      spinnerVisible = false;
    }
  };

  const renderSpinnerFrame = () => {
    if (!spinnerActive) return;
    const glyph = SPINNER_FRAMES[spinnerIdx % SPINNER_FRAMES.length];
    spinnerIdx = (spinnerIdx + 1) % SPINNER_FRAMES.length;
    process.stdout.write(`\r\x1b[K${glyph} Thinking… (Esc / Ctrl+C to cancel)`);
    spinnerVisible = true;
  };

  const showSpinner = () => {
    if (spinnerActive) return;
    spinnerActive = true;
    spinnerIdx = 0;
    renderSpinnerFrame();
    if (isStdoutTty) {
      spinnerTimer = setInterval(renderSpinnerFrame, SPINNER_TICK_MS);
      if (typeof spinnerTimer.unref === 'function') spinnerTimer.unref();
    }
  };

  let termRestored = false;
  let rawCtrl = null;
  const restoreTerminal = () => {
    if (termRestored) return;
    termRestored = true;
    if (rawCtrl) rawCtrl.close();
    clearSpinner();
    if (isStdinTty) {
      try {
        process.stdout.write('\x1b[?2004l');
      } catch {}
      try {
        process.stdin.setRawMode(false);
      } catch {}
    }
  };

  process.on('exit', restoreTerminal);

  let nextId = 1;
  const pending = new Map();
  let activeTurnHandler = null;
  let configOptions = [];
  let sessionId = '';
  let closed = false;
  let latestUsage = null;
  let activeModelPref = opts.model || '';
  let activeEffortPref = opts.effort ? (normalizeEffort(opts.effort) || '') : '';
  let child = null;
  let outRl = null;
  let errRl = null;

  const cleanExit = (code = 0) => {
    restoreTerminal();
    try {
      if (child) child.kill();
    } catch {}
    process.exit(code);
  };

  process.on('SIGTERM', () => cleanExit(0));
  process.on('SIGHUP', () => cleanExit(0));
  process.on('uncaughtException', (err) => {
    restoreTerminal();
    process.stderr.write(`dsh-bridge: uncaught: ${err?.message || err}\n`);
    try { if (child) child.kill(); } catch {}
    process.exit(1);
  });
  process.on('unhandledRejection', (err) => {
    restoreTerminal();
    process.stderr.write(`dsh-bridge: unhandled: ${err?.message || err}\n`);
    try { if (child) child.kill(); } catch {}
    process.exit(1);
  });

  const sendJson = (obj) => {
    if (closed || !child || !child.stdin.writable) return;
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

  const recordUsageUpdate = (upd) => {
    if (!upd || typeof upd !== 'object') return;
    const used = typeof upd.used === 'number' ? upd.used : (latestUsage?.used ?? null);
    const size = typeof upd.size === 'number' ? upd.size : (latestUsage?.size ?? null);
    let cost = latestUsage?.cost ?? null;
    if (typeof upd.cost === 'number') {
      cost = `${upd.cost}`;
    } else if (upd.cost && typeof upd.cost === 'object' && upd.cost.amount !== undefined) {
      cost = `${upd.cost.amount}${upd.cost.currency ? ` ${upd.cost.currency}` : ''}`;
    }
    latestUsage = { used, size, cost };
  };

  const attachAcpChild = (acpArgs, fatalOnSpawnError) => {
    closed = false;
    const proc = spawn(dshBin, acpArgs, {
      cwd,
      env: { ...process.env, DSH_PERMISSION_MODE: permissionMode },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    child = proc;

    proc.on('error', (err) => {
      if (child !== proc) return;
      if (!fatalOnSpawnError) {
        for (const [, p] of pending) p.reject(err);
        pending.clear();
        return;
      }
      restoreTerminal();
      process.stderr.write(`dsh-bridge: failed to launch \`${dshBin}\` --profile acp: ${err.message}\n`);
      process.exit(1);
    });

    outRl = readline.createInterface({ input: proc.stdout, crlfDelay: Infinity });
    outRl.on('line', (line) => {
      if (child !== proc) return;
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
        } else if (msg.method === 'session/update' && msg.params?.update?.sessionUpdate === 'usage_update') {
          recordUsageUpdate(msg.params.update);
          if (activeTurnHandler) activeTurnHandler.onNotification(msg.method, msg.params || {});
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

    errRl = readline.createInterface({ input: proc.stderr, crlfDelay: Infinity });
    errRl.on('line', (line) => {
      if (child !== proc) return;
      const t = line.trim();
      if (!t || (t.startsWith('[') && !t.toLowerCase().includes('error'))) return;
      const wasSpinning = spinnerActive;
      clearSpinner();
      process.stderr.write(`[dsh] ${t}\n`);
      if (wasSpinning) showSpinner();
    });

    proc.on('exit', (code) => {
      if (child !== proc) return;
      closed = true;
      clearSpinner();
      for (const [, p] of pending) p.reject(new Error(`dsh ACP exited (code=${code})`));
      pending.clear();
      if (activeTurnHandler) activeTurnHandler.onClose(code);
    });
  };

  let acpImagePromptEnabled = false;
  const visionPatchPath = ensureDshAcpVisionPatch();
  const initPayload = {
    protocolVersion: 1,
    clientCapabilities: {},
    clientInfo: { name: 'starfane-dsh-bridge', version: '2' },
  };
  try {
    if (visionPatchPath) {
      attachAcpChild(['--profile', 'acp', '--patch', visionPatchPath], false);
      try {
        const initRes = await rpcCall('initialize', initPayload);
        acpImagePromptEnabled = initRes?.agentCapabilities?.promptCapabilities?.image === true;
      } catch {
        const prev = child;
        child = null;
        try { prev?.kill(); } catch {}
        attachAcpChild(['--profile', 'acp'], true);
        const initRes = await rpcCall('initialize', initPayload);
        acpImagePromptEnabled = initRes?.agentCapabilities?.promptCapabilities?.image === true;
      }
    } else {
      attachAcpChild(['--profile', 'acp'], true);
      const initRes = await rpcCall('initialize', initPayload);
      acpImagePromptEnabled = initRes?.agentCapabilities?.promptCapabilities?.image === true;
    }
  } catch (e) {
    process.stderr.write(`dsh-bridge: initialize failed: ${e.message}\n`);
    cleanExit(1);
  }

  const applyModelAndEffortPrefs = async () => {
    if (activeModelPref) {
      const ch = resolveModelOption(configOptions, activeModelPref);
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
    if (activeEffortPref) {
      try {
        const upd = await rpcCall('session/set_config_option', {
          sessionId,
          configId: 'reasoning_effort',
          value: activeEffortPref,
        });
        if (Array.isArray(upd?.configOptions)) configOptions = upd.configOptions;
      } catch {}
    }
  };

  let sessVal;
  try {
    if (opts.resume) {
      try {
        sessVal = await rpcCall('session/resume', { sessionId: opts.resume, cwd, mcpServers: [] });
      } catch (firstErr) {
        const msg = String(firstErr?.message || firstErr || '');
        if (msg.includes('already owned by an active write handle') || msg.includes('session.lock')) {
          const rel = await tryReleaseIdleDesktopSessionLock(opts.resume, cwd);
          if (rel.released) {
            sessVal = await rpcCall('session/resume', { sessionId: opts.resume, cwd, mcpServers: [] });
          } else if (rel.reason) {
            throw new Error(`${msg} (${rel.reason})`);
          } else {
            throw firstErr;
          }
        } else {
          throw firstErr;
        }
      }
    } else {
      sessVal = await rpcCall('session/new', { cwd, mcpServers: [] });
    }
  } catch (e) {
    process.stderr.write(`dsh-bridge: session setup failed: ${e.message}\n`);
    cleanExit(1);
  }

  sessionId = (typeof sessVal?.sessionId === 'string' && sessVal.sessionId.trim()) || opts.resume;
  if (!sessionId) {
    process.stderr.write('dsh-bridge: missing sessionId in ACP response\n');
    cleanExit(1);
  }
  configOptions = Array.isArray(sessVal?.configOptions) ? sessVal.configOptions : [];

  await applyModelAndEffortPrefs();
  if (!activeModelPref) activeModelPref = currentModelValue(configOptions);
  if (!activeEffortPref) {
    const curEff = currentEffortName(configOptions);
    if (curEff && curEff !== 'default') activeEffortPref = curEff;
  }

  const printBanner = () => {
    const modelLbl = currentModelName(configOptions);
    const effortLbl = currentEffortName(configOptions);
    process.stdout.write(`\n[deepseek-harness] session=${sessionId} model=${modelLbl} effort=${effortLbl} cwd=${cwd}\n`);
    process.stdout.write(`[deepseek-harness] permissions=${permissionMode} | commands: /help, /status, /model [id], /effort [lvl], /new, /clear, /exit\n`);
  };

  stampTmuxDshSession(sessionId);
  printBanner();

  const lineQueue = [];
  let lineWaiter = null;
  let permState = null; // { spec, selectedIdx, buf, resolve, renderedLines }
  let stdinClosed = false;
  let inTurn = false;
  let turnCancelSent = false;
  let draft = '';
  let lastIdleCtrlCMs = 0;

  const pushSubmittedLine = (text) => {
    if (lineWaiter) {
      const w = lineWaiter;
      lineWaiter = null;
      w(text);
    } else {
      lineQueue.push(text);
    }
  };

  const cancelActiveTurn = (sourceLabel) => {
    clearSpinner();
    if (!turnCancelSent) {
      turnCancelSent = true;
      process.stderr.write(`\n${sourceLabel} [cancelling turn]\n`);
    }
    rpcNotify('session/cancel', { sessionId });
  };

  const handleIdleCtrlC = () => {
    const now = Date.now();
    if (draft.length === 0 && now - lastIdleCtrlCMs <= IDLE_CTRL_C_EXIT_WINDOW_MS) {
      process.stdout.write('\n');
      cleanExit(0);
      return;
    }
    draft = '';
    lastIdleCtrlCMs = now;
    process.stdout.write('\n(press Ctrl+C again within 2s or /exit to quit)\n❯ ');
  };

  const redrawPermissionMenu = (ps) => {
    const block = formatPermissionBlock(ps.spec, ps.selectedIdx);
    const lineCount = block.split('\n').length;
    if (isStdoutTty && ps.renderedLines > 0) {
      process.stdout.write(`\r\x1b[${ps.renderedLines - 1}A\x1b[J${block}`);
    } else {
      process.stdout.write(`\n${block}`);
    }
    ps.renderedLines = lineCount;
  };

  const finishPermission = (optionId) => {
    if (!permState) return;
    const ps = permState;
    permState = null;
    process.stdout.write('\n');
    ps.resolve(optionId);
  };

  let inRl = null;
  if (isStdinTty) {
    process.stdin.setRawMode(true);
    process.stdin.resume();
    process.stdout.write('\x1b[?2004h');

    let echoBuf = '';
    const flushEchoBuf = () => {
      if (echoBuf.length > 0) {
        process.stdout.write(echoBuf);
        echoBuf = '';
      }
    };

    rawCtrl = new RawInputController({
      onEvent(ev) {
        if (permState) {
          flushEchoBuf();
          const ps = permState;
          if (ev.type === 'up') {
            if (!ps.buf) {
              ps.selectedIdx = (ps.selectedIdx + ps.spec.menuOptions.length - 1) % ps.spec.menuOptions.length;
              redrawPermissionMenu(ps);
            }
            return;
          }
          if (ev.type === 'down') {
            if (!ps.buf) {
              ps.selectedIdx = (ps.selectedIdx + 1) % ps.spec.menuOptions.length;
              redrawPermissionMenu(ps);
            }
            return;
          }
          if (ev.type === 'escape') {
            finishPermission(ps.spec.rejectOnceOpt);
            return;
          }
          if (ev.type === 'ctrl_c') {
            finishPermission(ps.spec.rejectOnceOpt);
            if (inTurn) cancelActiveTurn('^C');
            return;
          }
          if (ev.type === 'backspace') {
            if (ps.buf.length > 0) {
              const chars = Array.from(ps.buf);
              const popped = chars.pop();
              ps.buf = chars.join('');
              const wide = popped && isWideChar(popped.codePointAt(0) ?? 0);
              process.stdout.write(wide ? '\b\b  \b\b' : '\b \b');
            }
            return;
          }
          if (ev.type === 'char') {
            const maxDigit = String(ps.spec.menuOptions.length);
            if (!ps.buf && ev.singleKey && ev.char >= '1' && ev.char <= maxDigit) {
              const res = classifyPermissionInput(ev.char, ps.spec, ps.selectedIdx);
              if (res.matched) {
                finishPermission(res.optionId);
                return;
              }
            }
            ps.buf += ev.char;
            process.stdout.write(ev.char);
            return;
          }
          if (ev.type === 'paste_char') {
            ps.buf += ev.char === '\n' ? ' ' : ev.char;
            return;
          }
          if (ev.type === 'enter') {
            const res = classifyPermissionInput(ps.buf, ps.spec, ps.selectedIdx);
            ps.buf = '';
            if (res.matched) {
              finishPermission(res.optionId);
            } else {
              ps.renderedLines = 0;
              process.stdout.write('\n[permission] Unrecognized input — enter 1-3 (or y/n + Enter, Esc to cancel):\n');
              redrawPermissionMenu(ps);
            }
            return;
          }
          return;
        }

        if (inTurn) {
          flushEchoBuf();
          if (ev.type === 'escape') {
            cancelActiveTurn('Esc');
            return;
          }
          if (ev.type === 'ctrl_c') {
            cancelActiveTurn('^C');
            return;
          }
          if (ev.type === 'char' || ev.type === 'paste_char') {
            draft += ev.char;
            return;
          }
          if (ev.type === 'alt_enter') {
            draft += '\n';
            return;
          }
          if (ev.type === 'backspace') {
            const chars = Array.from(draft);
            chars.pop();
            draft = chars.join('');
            return;
          }
          if (ev.type === 'enter') {
            const submitted = draft;
            draft = '';
            if (submitted.trim()) pushSubmittedLine(submitted);
          }
          return;
        }

        // Idle prompt handling
        if (ev.type === 'ctrl_c') {
          flushEchoBuf();
          handleIdleCtrlC();
          return;
        }
        if (ev.type === 'escape') {
          // Ignore bare Esc when idle so late Web UI interrupt keys never leak `^[` into draft
          return;
        }
        if (ev.type === 'ctrl_d') {
          flushEchoBuf();
          if (draft.length === 0) {
            stdinClosed = true;
            pushSubmittedLine(null);
          }
          return;
        }
        if (ev.type === 'ctrl_u') {
          echoBuf = '';
          draft = '';
          lastIdleCtrlCMs = 0;
          process.stdout.write('\r\x1b[K❯ ');
          return;
        }
        if (ev.type === 'backspace') {
          flushEchoBuf();
          if (draft.length > 0) {
            const chars = Array.from(draft);
            const popped = chars.pop();
            draft = chars.join('');
            if (popped !== '\n') {
              const wide = popped && isWideChar(popped.codePointAt(0) ?? 0);
              process.stdout.write(wide ? '\b\b  \b\b' : '\b \b');
            }
          }
          return;
        }
        if (ev.type === 'alt_enter') {
          flushEchoBuf();
          lastIdleCtrlCMs = 0;
          draft += '\n';
          process.stdout.write('\n');
          return;
        }
        if (ev.type === 'paste_char') {
          lastIdleCtrlCMs = 0;
          draft += ev.char;
          echoBuf += ev.char;
          return;
        }
        if (ev.type === 'char') {
          lastIdleCtrlCMs = 0;
          draft += ev.char;
          echoBuf += ev.char;
          return;
        }
        if (ev.type === 'enter') {
          flushEchoBuf();
          lastIdleCtrlCMs = 0;
          process.stdout.write('\n');
          const submitted = draft;
          draft = '';
          pushSubmittedLine(submitted);
        }
      },
    });

    process.stdin.on('data', (chunk) => {
      rawCtrl.feedBuffer(chunk);
      flushEchoBuf();
    });
    process.stdin.on('end', () => {
      rawCtrl.close();
      stdinClosed = true;
      if (permState) finishPermission(permState.spec.rejectOnceOpt);
      if (draft.trim()) {
        const leftover = draft;
        draft = '';
        pushSubmittedLine(leftover);
      } else {
        pushSubmittedLine(null);
      }
    });
  } else {
    // Non-TTY stdin fallback with 450ms (> paste_settle_ms=250ms) burst coalescing
    let pasteBuf = [];
    let pasteTimer = null;
    let inPipeBracketPaste = false;

    const flushPaste = () => {
      pasteTimer = null;
      if (!pasteBuf.length) return;
      const text = pasteBuf.join('\n');
      pasteBuf = [];
      pushSubmittedLine(text);
    };

    inRl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    inRl.on('line', (rawLine) => {
      let line = rawLine;
      if (line.includes(PASTE_START)) {
        inPipeBracketPaste = true;
        line = line.replaceAll(PASTE_START, '');
      }
      let endedBracket = false;
      if (line.includes(PASTE_END)) {
        inPipeBracketPaste = false;
        endedBracket = true;
        line = line.replaceAll(PASTE_END, '');
      }

      if (permState) {
        const ps = permState;
        const res = classifyPermissionInput(line, ps.spec, ps.selectedIdx);
        if (res.matched) {
          finishPermission(res.optionId);
        } else {
          ps.renderedLines = 0;
          process.stdout.write('\n[permission] Unrecognized input — enter 1-3 (or y/n + Enter, Esc to cancel):\n');
          redrawPermissionMenu(ps);
        }
        return;
      }

      if (!inPipeBracketPaste && !endedBracket && isSlashLine(line)) {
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
      if (!inPipeBracketPaste) {
        pasteTimer = setTimeout(flushPaste, NON_TTY_PASTE_COALESCE_MS);
      }
    });

    inRl.on('close', () => {
      if (pasteTimer) {
        clearTimeout(pasteTimer);
        flushPaste();
      }
      stdinClosed = true;
      if (permState) finishPermission(permState.spec.rejectOnceOpt);
      pushSubmittedLine(null);
    });
  }

  process.on('SIGINT', () => {
    if (permState) {
      finishPermission(permState.spec.rejectOnceOpt);
      if (inTurn) cancelActiveTurn('^C');
    } else if (inTurn) {
      cancelActiveTurn('^C');
    } else {
      handleIdleCtrlC();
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

  const printModelChoices = () => {
    const curVal = currentModelValue(configOptions);
    const curName = currentModelName(configOptions);
    const choices = extractModelChoices(configOptions);
    process.stdout.write(`[deepseek-harness] current model: ${curName}\n`);
    if (choices.length) {
      process.stdout.write(`[deepseek-harness] available models (${choices.length}):\n`);
      for (const ch of choices) {
        const mark = ch.value === curVal ? '*' : ' ';
        const idDisp = ch.provider ? `${ch.provider}/${ch.modelId}` : ch.modelId;
        const labelSuffix = ch.name && ch.name !== ch.modelId && ch.name !== idDisp ? ` (${ch.name})` : '';
        process.stdout.write(`  ${mark} ${idDisp}${labelSuffix}\n`);
      }
    }
    process.stdout.write('[deepseek-harness] usage: /model <id> or /model <provider>/<id>\n');
  };

  const printEffortStatus = () => {
    const cur = currentEffortName(configOptions);
    process.stdout.write(`[deepseek-harness] current reasoning_effort: ${cur} (choices: off | low | high | max)\n`);
    process.stdout.write('[deepseek-harness] usage: /effort <off|low|high|max>\n');
  };

  const printStatus = () => {
    const modelLbl = currentModelName(configOptions);
    const effortLbl = currentEffortName(configOptions);
    process.stdout.write(`[deepseek-harness] session=${sessionId}\n`);
    process.stdout.write(`  model=${modelLbl}  effort=${effortLbl}  permissions=${permissionMode}\n`);
    process.stdout.write(`  cwd=${cwd}\n`);
    if (latestUsage && (latestUsage.used !== null || latestUsage.size !== null || latestUsage.cost !== null)) {
      const usedStr = latestUsage.used !== null ? String(latestUsage.used) : '?';
      const sizeStr = latestUsage.size !== null ? String(latestUsage.size) : '?';
      const pctStr = (latestUsage.used !== null && latestUsage.size)
        ? ` (${((latestUsage.used / latestUsage.size) * 100).toFixed(1)}%)`
        : '';
      const costStr = latestUsage.cost ? `  cost=${latestUsage.cost}` : '';
      process.stdout.write(`  context=${usedStr}/${sizeStr} tokens${pctStr}${costStr}\n`);
    }
  };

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
      process.stdout.write(
        '[deepseek-harness] commands:\n'
        + '  /help                        Show available slash commands\n'
        + '  /status                      Show current session ID, model, effort, permissions, usage, and cwd\n'
        + '  /model [<provider/>model]    Show current model & choices, or switch model\n'
        + '  /effort [off|low|high|max]   Show current reasoning effort, or switch effort\n'
        + '  /new, /clear                 Close current session and start a fresh ACP session\n'
        + '  /exit, /quit, :q             Close session and exit\n❯ ',
      );
      continue;
    }

    if (trimmed === '/status') {
      printStatus();
      process.stdout.write('❯ ');
      continue;
    }

    if (trimmed === '/new' || trimmed === '/clear' || trimmed.startsWith('/new ') || trimmed.startsWith('/clear ')) {
      const isClear = trimmed === '/clear' || trimmed.startsWith('/clear ');
      const restPrompt = trimmed.startsWith('/new ')
        ? trimmed.slice(5).trim()
        : (trimmed.startsWith('/clear ') ? trimmed.slice(7).trim() : '');
      try {
        await rpcCall('session/close', { sessionId });
      } catch {}
      try {
        const fresh = await rpcCall('session/new', { cwd, mcpServers: [] });
        const nextSid = typeof fresh?.sessionId === 'string' && fresh.sessionId.trim();
        if (!nextSid) throw new Error('missing sessionId in session/new response');
        sessionId = nextSid;
        if (Array.isArray(fresh?.configOptions)) configOptions = fresh.configOptions;
        latestUsage = null;
        await applyModelAndEffortPrefs();
        stampTmuxDshSession(sessionId);
        if (isClear && isStdoutTty) {
          process.stdout.write('\x1b[2J\x1b[H');
        }
        printBanner();
        if (restPrompt) {
          queuedPrompt = restPrompt;
          continue;
        }
      } catch (e) {
        process.stderr.write(`[deepseek-harness] failed to start new session: ${e.message}\n`);
      }
      process.stdout.write('\n❯ ');
      continue;
    }

    if (trimmed === '/model') {
      printModelChoices();
      process.stdout.write('❯ ');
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
          activeModelPref = ch.value;
          process.stdout.write(`[deepseek-harness] switched model -> ${currentModelName(configOptions)}\n`);
        } catch (e) {
          process.stderr.write(`[deepseek-harness] model change failed: ${e.message}\n`);
        }
      } else {
        process.stderr.write(`[deepseek-harness] unknown model option: ${arg}\n`);
        printModelChoices();
      }
      process.stdout.write('❯ ');
      continue;
    }

    if (trimmed === '/effort') {
      printEffortStatus();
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
          activeEffortPref = eff;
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
    turnCancelSent = false;
    let inThought = false;
    let inText = false;
    const activeTools = new Map();

    activeTurnHandler = {
      onNotification(method, params) {
        if (method !== 'session/update') return;
        const upd = params?.update;
        if (!upd) return;
        const kind = upd.sessionUpdate;
        if (kind === 'agent_thought_chunk') {
          const t = upd?.content?.text;
          if (typeof t === 'string' && t.length > 0) {
            clearSpinner();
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
          if (typeof t === 'string' && t.length > 0) {
            clearSpinner();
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
          clearSpinner();
          if (inThought || inText) {
            process.stdout.write('\n');
            inThought = false;
            inText = false;
          }
          const callId = typeof upd.toolCallId === 'string' ? upd.toolCallId : '';
          const title = typeof upd.title === 'string' && upd.title.trim() ? upd.title.trim() : 'tool';
          const summary = summarizeRawInput(upd.rawInput);
          if (callId) activeTools.set(callId, { title, summary });
          process.stdout.write(summary ? `● ${title}(${summary})\n` : `● ${title}\n`);
          showSpinner();
        } else if (kind === 'tool_call_update') {
          clearSpinner();
          if (inThought || inText) {
            process.stdout.write('\n');
            inThought = false;
            inText = false;
          }
          const status = typeof upd.status === 'string' ? upd.status : 'completed';
          const rawPreview = upd?.content?.[0]?.content?.text;
          const preview = typeof rawPreview === 'string' ? truncate(rawPreview, 120) : '';
          process.stdout.write(preview ? `  ⎿ [${status}] ${preview}\n` : `  ⎿ ${status}\n`);
          showSpinner();
        } else if (kind === 'usage_update') {
          recordUsageUpdate(upd);
        }
      },
      async onRequest(id, method, params) {
        if (method !== 'session/request_permission') return;
        const spec = resolvePermissionSpec(params, activeTools);
        let chosenOptionId = spec.allowOnceOpt;
        if (permissionMode !== 'danger-full-access') {
          clearSpinner();
          if (inThought || inText) {
            process.stdout.write('\n');
            inThought = false;
            inText = false;
          }
          const block = formatPermissionBlock(spec, 0);
          process.stdout.write(`\n${block}`);
          chosenOptionId = await new Promise((res) => {
            permState = {
              spec,
              selectedIdx: 0,
              buf: '',
              resolve: res,
              renderedLines: block.split('\n').length,
            };
          });
          if (inTurn && !closed) showSpinner();
        }
        rpcReply(id, { outcome: { outcome: 'selected', optionId: chosenOptionId } });
      },
      onClose() {
        clearSpinner();
        if (permState) finishPermission(permState.spec.rejectOnceOpt);
      },
    };

    const fullBlocks = buildPromptBlocks(input, cwd, { allowInlineImages: true });
    const hasInlineImages = fullBlocks.some((b) => b.type === 'image');
    const promptBlocks = (!acpImagePromptEnabled && hasInlineImages)
      ? buildPromptBlocks(input, cwd, { allowInlineImages: false })
      : fullBlocks;
    if (!acpImagePromptEnabled && hasInlineImages) {
      process.stdout.write('\n[deepseek-harness] 当前模型不支持原生多模态图片直传，已自动转为传递本地图片路径\n');
    }
    showSpinner();
    try {
      await rpcCall('session/prompt', {
        sessionId,
        prompt: promptBlocks,
      });
    } catch (e) {
      if (hasInlineImages && acpImagePromptEnabled && isAcpImageUnsupportedError(e)) {
        clearSpinner();
        process.stdout.write('\n[deepseek-harness] 当前模型不支持原生多模态图片直传，已自动降级为传递本地图片路径重试\n');
        showSpinner();
        try {
          await rpcCall('session/prompt', {
            sessionId,
            prompt: buildPromptBlocks(input, cwd, { allowInlineImages: false }),
          });
        } catch (retryErr) {
          clearSpinner();
          process.stderr.write(`\n[dsh] turn error: ${retryErr.message}\n`);
        }
      } else {
        clearSpinner();
        process.stderr.write(`\n[dsh] turn error: ${e.message}\n`);
      }
    }
    clearSpinner();
    activeTurnHandler = null;
    inTurn = false;
    turnCancelSent = false;
    if (inThought || inText) process.stdout.write('\n');
    if (!closed) process.stdout.write('\n❯ ');
  }

  try {
    if (!closed && sessionId) {
      await rpcCall('session/close', { sessionId });
    }
  } catch {}
  if (inRl) inRl.close();
  cleanExit(0);
}

const isMainModule = (() => {
  if (!process.argv[1]) return false;
  try {
    return fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return true;
  }
})();

if (isMainModule) {
  main().catch((e) => {
    process.stderr.write(`dsh-bridge: fatal: ${e?.message || e}\n`);
    process.exit(1);
  });
}
