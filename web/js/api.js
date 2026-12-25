// starfane web console — HTTP client, SSE stream, true cursor pagination, and background polling
import {
  AGENTS,
  HEALTH_TIMEOUT_MS,
  MAX_ACTIVITY,
  MAX_BACKOFF_MS,
  PREVIEW_LINES,
  PREVIEW_PAGE_STEP,
  RECONNECT_STEPS_MS,
  REQUEST_TIMEOUT_MS,
  SSE_TYPES,
  starfaneSlash,
  TOKEN_KEY,
  TRANSCRIPT_LIMIT,
  TRANSCRIPT_PAGE_STEP,
} from './constants.js';
import { $, deliveryText, errText, toast } from './dom.js';
import { L, setLang } from './i18n.js';
import {
  APP,
  COMPACT_TRANSCRIPT_THRESHOLD,
  S,
  UI,
  addOptimisticTurn,
  agentPoliciesDiffSig,
  applyDiscoveryState,
  applyNotifiersSnapshot,
  autoSpawnedSig,
  bumpSessionsRev,
  discoveryPolicySig,
  normalizeDiscoveryPolicy,
  currentSession,
  enc,
  fmtRtt,
  hasOptimisticTurn,
  hashMessage,
  hashStr,
  hashTranscriptPayload,
  hostBackupsDiffSig,
  hostDisplayName,
  hostOf,
  hostStatusLabel,
  hydrateSessions,
  isRemoteWebClient,
  isSystemWakePrompt,
  markPendingRewindHandoff,
  migrateSessionSelection,
  pickDefaultSession,
  preserveHydratedMetrics,
  pruneStaleSessionCaches,
  pvKeyOf,
  pvModeOf,
  pvReqSeq,
  reconcileOptimisticTurns,
  recordHubRttSample,
  removeOptimisticTurn,
  sessionRecordEqual,
  setLiveTailEntry,
  setPreviewEntry,
  setTranscriptEntry,
  stateText,
  syncOverviewSig,
  trLimitOf,
  trReqSeq,
  updateOptimisticTurnStatus,
  upsertHosts,
  upsertPipeline,
  upsertSession,
  workspaceHash,
} from './store.js';
export { markPendingRewindHandoff };
import { linkedDocsSig } from './linked_docs.js';
import { applyTerminalFontConfig } from './terminal.js';

const docTitleRefetchScheduled = new Set();

function scheduleDocTitleRefetch(sessionId, linkedDocs) {
  if (!sessionId || !Array.isArray(linkedDocs) || !linkedDocs.length) return;
  const unresolved = linkedDocs
    .filter((d) => !d.title && d.resolvable === true && d.token)
    .map((d) => `${d.provider || 'feishu'}:${d.kind}:${d.token}`);
  if (!unresolved.length) return;
  const key = `${sessionId}|${unresolved.join(',')}`;
  if (docTitleRefetchScheduled.has(key)) return;
  docTitleRefetchScheduled.add(key);
  if (docTitleRefetchScheduled.size > 256) docTitleRefetchScheduled.clear();
  setTimeout(() => {
    if (currentSession()?.session_id === sessionId) {
      loadTranscript(sessionId, { silent: true });
    }
  }, 1800);
}

export class ApiError extends Error {
  constructor(code, message, status) {
    super(message);
    this.code = code;
    this.status = status;
  }
}

export function authHeaders() {
  const t = localStorage.getItem(TOKEN_KEY);
  return t ? { 'X-Starfane-Token': t } : {};
}

const urlEtags = new Map();
const MAX_URL_ETAGS = 512;
const NOT_MODIFIED = Symbol('NOT_MODIFIED');

export function invalidateTranscriptEtag(sessionId) {
  if (!sessionId) return;
  const prefix = `/api/sessions/${enc(sessionId)}/transcript`;
  for (const k of urlEtags.keys()) {
    if (k === prefix || k.startsWith(`${prefix}?`)) {
      urlEtags.delete(k);
    }
  }
}

export async function api(method, path, body, opts = {}) {
  const ctl = new AbortController();
  const extSig = opts?.signal;
  const onExtAbort = extSig ? () => ctl.abort() : null;
  if (extSig) {
    if (extSig.aborted) {
      throw new ApiError('aborted', L('请求已取消', 'Request aborted'), 0);
    }
    extSig.addEventListener('abort', onExtAbort, { once: true });
  }
  const timeoutMs = Number.isFinite(opts?.timeoutMs) && opts.timeoutMs > 0
    ? opts.timeoutMs
    : REQUEST_TIMEOUT_MS;
  const timer = setTimeout(() => ctl.abort(), timeoutMs);
  const useEtag = method === 'GET' && Boolean(opts?.useEtag);
  const cachedEtag = useEtag && !opts?.forceBypassEtag ? urlEtags.get(path) : null;
  let res;
  try {
    res = await fetch(path, {
      method,
      credentials: 'same-origin',
      signal: ctl.signal,
      headers: {
        Accept: 'application/json',
        ...(cachedEtag ? { 'If-None-Match': cachedEtag } : {}),
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...authHeaders(),
      },
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
  } catch (e) {
    if (extSig?.aborted) {
      throw new ApiError('aborted', L('请求已取消', 'Request aborted'), 0);
    }
    throw new ApiError('unavailable', e.name === 'AbortError' ? L('请求超时', 'Request timed out') : L(`无法连接本地 daemon（${e.message}）`, `Cannot connect to local daemon (${e.message})`), 0);
  } finally {
    clearTimeout(timer);
    if (extSig && onExtAbort) extSig.removeEventListener('abort', onExtAbort);
  }
  if (cachedEtag && res.status === 304) {
    return NOT_MODIFIED;
  }
  let env = null;
  try { env = await res.json(); } catch { env = null; }
  if (res.status === 401 || (res.status === 403 && S.authEnabled && env?.error?.code === 'unauthorized')) {
    if (S.authEnabled) { S.authNeeded = true; APP.schedule(); }
    throw new ApiError('unauthorized', env?.error?.message || L('需要认证 token', 'Authentication token required'), res.status);
  }
  if (!res.ok || !env || env.ok === false) {
    throw new ApiError(env?.error?.code || 'internal', env?.error?.message || `HTTP ${res.status}`, res.status);
  }
  if (useEtag) {
    const nextEtag = res.headers?.get?.('etag') || res.headers?.get?.('ETag') || '';
    if (nextEtag) {
      if (urlEtags.size >= MAX_URL_ETAGS && !urlEtags.has(path)) {
        const oldest = urlEtags.keys().next().value;
        if (oldest !== undefined) urlEtags.delete(oldest);
      }
      urlEtags.set(path, nextEtag);
    }
  }
  return env.data !== undefined ? env.data : env;
}

export const qs = (o) => {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(o)) if (v !== '' && v != null) p.set(k, v);
  const s = p.toString();
  return s ? `?${s}` : '';
};

export async function act(key, fn, ok) {
  if (UI.busy.has(key)) return undefined;
  UI.busy.add(key);
  APP.schedule();
  try {
    const r = await fn();
    if (ok) {
      const m = typeof ok === 'function' ? ok(r) : ok;
      if (m) toast(m.msg || m, m.kind || 'ok');
    }
    return r;
  } catch (e) {
    toast(errText(e), 'err');
    return undefined;
  } finally {
    UI.busy.delete(key);
    APP.schedule();
  }
}

const sessionHashCache = new WeakMap();

function hashSessionPair(s) {
  if (!s || typeof s !== 'object') return [0, 0];
  const cached = sessionHashCache.get(s);
  if (cached) return cached;
  const raw = `${s.session_id}|${s.host_id || 'local'}|${s.host_display_name || ''}|${s.mux_kind || ''}|${s.state}|${s.state_since_ms || 0}|${s.tmux_label || ''}|${s.tmux_target || ''}|${s.pane || ''}|${s.model || ''}|${s.effort || ''}|${s.resume_id || ''}|${s.rollover_from || ''}|${s.rollover_to || ''}|${s.suspended_at_ms || 0}|${s.last_message || ''}|${s.last_error || ''}|${s.recovery?.status || ''}:${s.recovery?.attempt || 0}:${s.recovery?.max_retries || 0}:${s.recovery?.next_retry_ms || 0}:${s.recovery?.detail || ''}|${s.transcript_path || ''}|${s.last_event_ms || 0}|${s.subagent_count || 0}|${s.metrics?.context_used_pct ?? ''}|${s.metrics?.tps ?? ''}|${s.metrics?.ttft_ms ?? ''}|${s.metrics?.avg_ttft_ms ?? ''}|${s.metrics?.total_input_tokens ?? ''}|${s.metrics?.total_output_tokens ?? ''}|${s.metrics?.total_cache_read_tokens ?? ''}|${s.metrics?.recent_turn_count ?? s.metrics?.recent_turns?.length ?? 0}|${s.metrics?.recent_turns?.at(-1)?.ts_ms || 0}`;
  let h1 = 2166136261;
  let h2 = 0x811c9dc5 ^ 0x9e3779b9;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw.charCodeAt(i);
    h1 ^= ch;
    h1 = Math.imul(h1, 16777619);
    h2 ^= (ch + i);
    h2 = Math.imul(h2, 2246822507);
  }
  const pair = [h1 >>> 0, h2 >>> 0];
  sessionHashCache.set(s, pair);
  return pair;
}

export function sessionsDiffSig(map) {
  let xor1 = 0;
  let xor2 = 0;
  let sum1 = 0;
  let sum2 = 0;
  let mix = 0;
  let count = 0;
  for (const s of map.values()) {
    const [h1, h2] = hashSessionPair(s);
    xor1 = (xor1 ^ h1) >>> 0;
    xor2 = (xor2 ^ h2) >>> 0;
    sum1 = (sum1 + h1) >>> 0;
    sum2 = (sum2 + h2) >>> 0;
    mix = (mix + Math.imul(h1 ^ 0x9e3779b1, h2 | 1)) >>> 0;
    count++;
  }
  return `${count}:${xor1.toString(16)}:${xor2.toString(16)}:${sum1.toString(16)}:${sum2.toString(16)}:${mix.toString(16)}`;
}

function hostsDiffSig(list) {
  return (list || [])
    .map((h) => `${h.id}|${h.display_name}|${h.status}|${h.session_count || 0}|${h.rtt_ms ?? ''}|${h.sync_ms ?? ''}|${h.next_retry_ms ?? ''}|${h.retry_paused ? 1 : 0}|${h.has_ssh_target ? 1 : 0}|${h.auto_suspend_idle_mins ?? ''}|${h.error || ''}`)
    .sort()
    .join('\n');
}

function attentionDiffSig(list) {
  return (list || [])
    .map((a) => `${a?.kind || ''}|${a?.pipeline_id || ''}|${a?.session_id || ''}|${a?.review_id || ''}|${a?.since_ms || 0}|${a?.title || ''}`)
    .sort()
    .join('\n');
}

function hostBackupTriggerSig(hostsMapOrList, sessionsMap) {
  const hostsArr = Array.isArray(hostsMapOrList)
    ? hostsMapOrList
    : [...(hostsMapOrList?.values?.() || [])];
  const liveByHost = new Map();
  const workingByHost = new Map();
  for (const s of (sessionsMap?.values?.() || [])) {
    if (!s || s.is_subagent || s.state === 'ended') continue;
    const hid = hostOf(s);
    liveByHost.set(hid, (liveByHost.get(hid) || 0) + 1);
    if (s.state === 'working') {
      workingByHost.set(hid, (workingByHost.get(hid) || 0) + 1);
    }
  }
  return hostsArr
    .filter((h) => h && h.id)
    .map((h) => `${h.id}:${h.status || 'online'}:${h.session_count || 0}:${liveByHost.get(h.id) || 0}:${workingByHost.get(h.id) || 0}`)
    .sort()
    .join('|');
}

export function sessionNeedsLiveTail(s, tr) {
  if (!s) return false;
  if (['error', 'needs_permission', 'needs_input'].includes(s.state)) return true;
  if (s.agent === 'dsh' && (s.state === 'working' || hasOptimisticTurn(s.session_id))) return true;
  if (!tr || tr.state !== 'ok' || tr.source !== 'transcript' || !tr.messages.length) return true;
  const r = tr.messages[tr.messages.length - 1]?.role;
  return r === 'user' || r === 'system';
}

let stateSyncBusy = false;
let stateSyncPendingRefresh = false;
export async function syncStateSilent({ refreshActive = false } = {}) {
  if (document.hidden || !S.loaded || S.authNeeded) return;
  if (stateSyncBusy) {
    if (refreshActive) stateSyncPendingRefresh = true;
    return;
  }
  stateSyncBusy = true;
  stateSyncPendingRefresh = false;
  try {
    const prevCur = currentSession();
    const st = await api('GET', '/api/state', undefined, { useEtag: true });
    if (st === NOT_MODIFIED) return;
    if (checkUiHash(st?.ui_hash)) return;
    if (typeof st?.uptime_ms === 'number') S.uptimeMs = st.uptime_ms;
    const prevSig = sessionsDiffSig(S.sessions);
    const prevHostsSig = hostsDiffSig([...S.hosts.values()]);
    const prevBackupTrigSig = hostBackupTriggerSig(S.hosts, S.sessions);
    const prevPolSig = agentPoliciesDiffSig(S.agentPolicies);
    const prevAutoSig = autoSpawnedSig(S.autoSpawnedIds);
    const prevDiscPolSig = discoveryPolicySig(S.discoveryPolicy);
    const prevAttnSig = attentionDiffSig(S.attention);
    const prevPipe = [...S.pipelines.values()].map((p) => `${p.id}:${p.status}:${p.updated_ms || 0}`).sort().join(',');
    const nextSessions = new Map();
    for (const s of st.sessions || []) {
      if (!s || !s.session_id) continue;
      if (s.state === 'ended' && (s.discovered_only || !UI.showEnded)) continue;
      const old = S.sessions.get(s.session_id);
      const merged = preserveHydratedMetrics(old, s);
      nextSessions.set(merged.session_id, (old && sessionRecordEqual(old, merged)) ? old : merged);
    }
    for (const [id, old] of S.sessions.entries()) {
      if (old.is_subagent && old.parent_session_id && nextSessions.has(old.parent_session_id) && !nextSessions.has(id)) {
        nextSessions.set(id, old);
      }
    }
    if (UI.selSession && (!nextSessions.has(UI.selSession) || (nextSessions.get(UI.selSession)?.state === 'ended' && !UI.showEnded))) {
      const prevSel = S.sessions.get(UI.selSession);
      const pane = prevSel?.pane;
      const repl = pane ? [...nextSessions.values()].find((x) => !x.is_subagent && x.state !== 'ended' && x.pane === pane) : null;
      if (repl) migrateSessionSelection(UI.selSession, repl.session_id);
      else UI.selSession = null;
    }
    const nextSig = sessionsDiffSig(nextSessions);
    const nextHostsSig = hostsDiffSig(st.hosts || []);
    const nextPolicies = st.agent_policies && typeof st.agent_policies === 'object' ? st.agent_policies : {};
    const nextPolSig = agentPoliciesDiffSig(nextPolicies);
    const nextAutoIds = Array.isArray(st.auto_spawned_ids) ? st.auto_spawned_ids : [];
    const nextAutoSet = new Set(nextAutoIds.map((x) => String(x || '').trim()).filter(Boolean));
    const nextAutoSig = autoSpawnedSig(nextAutoSet);
    const nextDiscPol = st.discovery_policy && typeof st.discovery_policy === 'object'
      ? normalizeDiscoveryPolicy(st.discovery_policy)
      : S.discoveryPolicy;
    const nextDiscPolSig = discoveryPolicySig(nextDiscPol);
    const nextCustomAgents = Array.isArray(st.custom_agents) ? st.custom_agents : [];
    const prevCustomSig = (S.customAgents || []).map((c) => `${c.id}:${c.display_name || ''}:${c.default_model || ''}`).join('|');
    const nextCustomSig = nextCustomAgents.map((c) => `${c.id}:${c.display_name || ''}:${c.default_model || ''}`).join('|');
    const nextPipelines = new Map();
    for (const p of st.pipelines || []) if (p && p.id) nextPipelines.set(p.id, p);
    const nextPipe = [...nextPipelines.values()].map((p) => `${p.id}:${p.status}:${p.updated_ms || 0}`).sort().join(',');
    const nextAttn = st.attention || [];
    const nextAttnSig = attentionDiffSig(nextAttn);
    const nextDiskAlerts = Array.isArray(st.disk_alerts) ? st.disk_alerts : [];
    const prevDiskSig = (S.diskAlerts || []).map((a) => `${a.id}:${a.file_size_bytes}:${a.updated_ms}`).join('|');
    const nextDiskSig = nextDiskAlerts.map((a) => `${a.id}:${a.file_size_bytes}:${a.updated_ms}`).join('|');
    const nextDbObj = st.agy_db_sizes && typeof st.agy_db_sizes === 'object' ? st.agy_db_sizes : {};
    const prevDbSig = [...(S.agyDbSizes?.entries?.() || [])].map(([k, v]) => `${k}:${Math.floor(v / 1048576)}`).sort().join('|');
    const nextDbSig = Object.entries(nextDbObj).map(([k, v]) => `${k}:${Math.floor((Number(v) || 0) / 1048576)}`).sort().join('|');
    const diskChanged = prevDiskSig !== nextDiskSig || prevDbSig !== nextDbSig;
    if (diskChanged) {
      S.diskAlerts = nextDiskAlerts;
      S.agyDbSizes = new Map(Object.entries(nextDbObj).map(([k, v]) => [k, Number(v) || 0]));
    }
    const notifyChanged = applyNotifiersSnapshot(st);
    const prevTodayTok = S.todayUsage?.total_tokens ?? null;
    S.todayUsage = st.today_usage || null;
    const nextTodayTok = S.todayUsage?.total_tokens ?? null;
    const prevMemCount = S.memoryActiveCount;
    const prevMemChangeMs = S.memorySync?.last_change_ms || 0;
    if (typeof st.memory_count === 'number') S.memoryActiveCount = st.memory_count;
    if (st.memory_sync && typeof st.memory_sync === 'object') S.memorySync = st.memory_sync;
    const memChanged = prevMemCount !== S.memoryActiveCount || prevMemChangeMs !== (S.memorySync?.last_change_ms || 0);
    const quotaChanged = applyQuotaSnapshots(st.quota_snapshots);
    const changed = prevSig !== nextSig || prevHostsSig !== nextHostsSig || prevPolSig !== nextPolSig || prevAutoSig !== nextAutoSig || prevDiscPolSig !== nextDiscPolSig || prevCustomSig !== nextCustomSig || prevPipe !== nextPipe || prevAttnSig !== nextAttnSig || diskChanged || notifyChanged || prevTodayTok !== nextTodayTok || memChanged || quotaChanged;
    S.lastSeq = Math.max(S.lastSeq, st.event_seq || 0);
    if (st.terminal_font || st.has_user_term_font) applyTerminalFontConfig(st.terminal_font || '', !!st.has_user_term_font);
    if (changed) {
      const stateChangedAt = Date.now();
      const stateChangedIds = [];
      const autoCompactIds = [];
      for (const [id, s] of nextSessions.entries()) {
        const old = S.sessions.get(id);
        if (old && old.state !== s.state) {
          sessionStateChangedAt.set(id, stateChangedAt);
          stateChangedIds.push(id);
          if (old.state === 'working' && s.state === 'idle' && S.autoCompactAgyOnIdle?.has(id)) {
            S.autoCompactAgyOnIdle.delete(id);
            autoCompactIds.push(id);
          }
        }
      }
      S.sessions = nextSessions;
      for (const id of stateChangedIds) {
        if (hasOptimisticTurn(id)) reconcileOptimisticTurns(id);
      }
      bumpSessionsRev();
      pruneStaleSessionCaches();
      S.pipelines = nextPipelines;
      S.pipelinesRev = (S.pipelinesRev + 1) | 0;
      S.attention = nextAttn;
      S.agentPolicies = nextPolicies;
      S.autoSpawnedIds = nextAutoSet;
      S.discoveryPolicy = nextDiscPol;
      S.customAgents = nextCustomAgents;
      if (Array.isArray(st.hosts)) upsertHosts(st.hosts);
      pickDefaultSession();
      APP.schedulePassive();
      for (const id of autoCompactIds) {
        queueMicrotask(() => compactAgyDbApi(id));
      }
    }
    const nextBackupTrigSig = hostBackupTriggerSig(S.hosts, S.sessions);
    if (prevBackupTrigSig !== nextBackupTrigSig) {
      loadHostBackupsStatus({ silent: true });
    }
    if (memChanged && (UI.view === 'memory' || S.memoriesState === 'ok')) {
      loadMemories({ silent: true });
    }
    const nextCur = currentSession();
    if (
      nextCur
      && nextCur.state !== 'ended'
      && (
        refreshActive
        || !prevCur
        || prevCur.session_id !== nextCur.session_id
        || prevCur.state !== nextCur.state
        || prevCur.last_message !== nextCur.last_message
        || prevCur.last_error !== nextCur.last_error
        || prevCur.transcript_path !== nextCur.transcript_path
        || prevCur.last_event_ms !== nextCur.last_event_ms
      )
    ) {
      loadSessionOutput(nextCur, { silent: true });
    }
  } catch { /* silent fallback */ } finally {
    stateSyncBusy = false;
    if (stateSyncPendingRefresh) {
      stateSyncPendingRefresh = false;
      queueMicrotask(() => syncStateSilent({ refreshActive: true }));
    }
  }
}

let loadAllInFlight = false;
let loadAllPromise = null;
export function loadAll() {
  if (loadAllPromise) return loadAllPromise;
  const wasLoaded = S.loaded;
  loadAllInFlight = true;
  S.lastLoad = Date.now();
  loadAllPromise = (async () => {
    try {
      const st = await api('GET', '/api/state');
      S.lastLoad = Date.now();
      if (checkUiHash(st?.ui_hash)) return;
      if (setLang(st.lang)) S.slashCmds.clear();
      S.version = st.version || S.version;
      if (typeof st?.uptime_ms === 'number') S.uptimeMs = st.uptime_ms;
      S.lastSeq = st.event_seq || 0;
      S.pipelines = new Map();
      S.pipelinesRev = (S.pipelinesRev + 1) | 0;
      if (Array.isArray(st.hosts)) upsertHosts(st.hosts);
      S.agentPolicies = st.agent_policies && typeof st.agent_policies === 'object' ? st.agent_policies : {};
      S.customAgents = Array.isArray(st.custom_agents) ? st.custom_agents : [];
      applyDiscoveryState(st);
      applyTerminalFontConfig(st.terminal_font || '', !!st.has_user_term_font);
      hydrateSessions(st.sessions || []);
      (st.pipelines || []).forEach(upsertPipeline);
      S.attention = st.attention || [];
      S.diskAlerts = Array.isArray(st.disk_alerts) ? st.disk_alerts : [];
      S.agyDbSizes = new Map(
        Object.entries(st.agy_db_sizes && typeof st.agy_db_sizes === 'object' ? st.agy_db_sizes : {})
          .map(([k, v]) => [k, Number(v) || 0]),
      );
      S.todayUsage = st.today_usage || null;
      applyQuotaSnapshots(st.quota_snapshots);
      if (typeof st.memory_count === 'number') S.memoryActiveCount = st.memory_count;
      if (st.memory_sync && typeof st.memory_sync === 'object') S.memorySync = st.memory_sync;
      applyNotifiersSnapshot(st);
      S.loaded = true;
      S.loadError = null;
      S.authNeeded = false;
      pickDefaultSession();
      if (wasLoaded && UI.view === 'workspace') {
        const cur = currentSession();
        if (cur && cur.state !== 'ended') {
          loadSessionOutput(cur, { silent: true, force: true });
        }
      }
      if (!Array.isArray(st.notifiers) && !Array.isArray(st.details)) {
        loadNotifiers({ silent: true });
      }
      loadSyncOverview({ silent: true });
      loadHostBackupsStatus({ silent: true });
    } catch (e) {
      S.loadError = errText(e);
    } finally {
      loadAllInFlight = false;
      loadAllPromise = null;
    }
    APP.schedule();
  })();
  return loadAllPromise;
}

const trInFlight = new Set();
const pvInFlight = new Set();
const trAbortCtrls = new Map();
const pvAbortCtrls = new Map();
const trPrefetchInFlight = new Map();

export function abortInactiveOutputLoads(keepSid, keepPane) {
  for (const [sid, ctl] of trAbortCtrls.entries()) {
    if (sid !== keepSid) {
      ctl.abort();
      trAbortCtrls.delete(sid);
    }
  }
  for (const [key, ctl] of pvAbortCtrls.entries()) {
    const pane = key.split(':')[0];
    if (pane && pane !== keepPane) {
      ctl.abort();
      pvAbortCtrls.delete(key);
    }
  }
}
const pvPrefetchInFlight = new Map();
const trPendingRefetch = new Set();
const pvPendingRefetch = new Map();
const tmuxSessInFlight = new Set();
const sessionPollAt = new Map();
const sessionStateChangedAt = new Map();
const postIdleTimers = new Map();
const sessionOutputFallbackTimers = new Map();
const SESSION_OUTPUT_FALLBACK_MS = 350;
let lastSseConnectAt = 0;
let uiReloading = false;
let uiUpdateNotifiedHash = '';
let healthInFlight = false;
let recoveryTimer = 0;
let recoveryAttempt = 0;
let restartingSince = 0;

// ---------------------------------------------------------------------------
// Multi-tab single-leader SSE multiplexing (works on plain HTTP without
// Secure Context / navigator.locks; falls back cleanly when BroadcastChannel
// is unavailable).
// ---------------------------------------------------------------------------
const SSE_CHAN_NAME = 'starfane_sse_v1';
const SSE_LEASE_KEY = 'starfane_sse_leader';
const SSE_HB_MS = 2000;
const SSE_LEASE_TTL_MS = 6000;
const SSE_VISIBLE_CONTEND_MS = 60;
const SSE_HIDDEN_CONTEND_DELAY_MS = 600;
const SSE_RECONNECT_ACK_MS = 1000;
const SSE_NO_BC_HIDDEN_CLOSE_MS = 10000;

function makeTabId() {
  const prefix = String(Date.now()).padStart(13, '0');
  try {
    if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
      const buf = new Uint32Array(2);
      crypto.getRandomValues(buf);
      return `${prefix}-${buf[0].toString(36)}-${buf[1].toString(36)}`;
    }
  } catch { /* fallback below */ }
  return `${prefix}-${Math.random().toString(36).slice(2, 10)}`;
}

const TAB_ID = makeTabId();
const HAS_BC = typeof BroadcastChannel === 'function';
let sseChannel = null;
let sseIsLeader = !HAS_BC;
let sseHbTimer = 0;
let sseContendTimer = 0;
let sseReconnectWaitTimer = 0;
let sseHiddenCloseTimer = 0;
let sseLastLeaderHbAt = 0;
let sseLeaderKnown = false;
let sseLifecycleBound = false;
let pendingFullReloadOnVisible = false;
let contendingStartedAt = 0;
let sseBestContender = null;

export function isSseLeader() {
  if (!HAS_BC) return true;
  return sseIsLeader;
}

function readSseLease() {
  try {
    const raw = localStorage.getItem(SSE_LEASE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed.id === 'string' && typeof parsed.ts === 'number') {
      return parsed;
    }
  } catch { /* ignore unreadable/corrupt storage */ }
  return null;
}

function writeSseLease(ts = Date.now()) {
  try {
    localStorage.setItem(SSE_LEASE_KEY, JSON.stringify({ id: TAB_ID, ts }));
  } catch { /* ignore quota / private mode restrictions */ }
}

function clearOwnSseLease() {
  try {
    const cur = readSseLease();
    if (cur && cur.id === TAB_ID) {
      localStorage.removeItem(SSE_LEASE_KEY);
    }
  } catch { /* ignore */ }
}

function isLeaseValid(lease, now = Date.now()) {
  return Boolean(
    lease
    && typeof lease.id === 'string'
    && typeof lease.ts === 'number'
    && (now - lease.ts) <= SSE_LEASE_TTL_MS,
  );
}

let onSessionSeenBroadcast = null;

/** Register a cross-tab listener invoked when another tab reports seeing a session turn. */
export function setOnSessionSeenBroadcast(fn) {
  onSessionSeenBroadcast = typeof fn === 'function' ? fn : null;
}

/** Broadcast a monotonic foreground read-receipt across tabs on `starfane_sse_v1`. */
export function broadcastSessionSeen(sessionId, seenStateSinceMs) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  postSseMux({
    kind: 'session_seen',
    id: TAB_ID,
    sid,
    state_since_ms: Number(seenStateSinceMs) || 0,
  });
}

function postSseMux(msg) {
  if (!sseChannel) return;
  try {
    sseChannel.postMessage(msg);
  } catch { /* channel closed */ }
}

function broadcastLeaderState() {
  if (!HAS_BC || !sseIsLeader) return;
  const ts = Date.now();
  writeSseLease(ts);
  postSseMux({
    kind: 'leader_hb',
    id: TAB_ID,
    ts,
    visible: !document.hidden,
    conn: S.conn,
    lastSseAt: S.lastSseAt,
    restarting: S.restarting,
  });
}

function broadcastConnState() {
  if (!HAS_BC || !sseIsLeader) return;
  postSseMux({
    kind: 'conn',
    id: TAB_ID,
    conn: S.conn,
    lastSseAt: S.lastSseAt,
    restarting: S.restarting,
  });
}

function stepDownAsLeader({ clearLease = true } = {}) {
  const wasLeader = sseIsLeader;
  sseIsLeader = false;
  clearTimeout(sseContendTimer);
  sseContendTimer = 0;
  clearTimeout(S.reconnectTimer);
  S.reconnectTimer = 0;
  if (S.es) {
    S.es.close();
    S.es = null;
  }
  if (clearLease) clearOwnSseLease();
  return wasLeader;
}

function shouldYieldToPeer(peerId, peerVisible) {
  if (!peerId || peerId === TAB_ID) return false;
  const selfVisible = !document.hidden;
  if (Boolean(peerVisible) && !selfVisible) return true;
  if (!peerVisible && selfVisible) return false;
  return peerId < TAB_ID;
}

function becomeLeaderAndConnect() {
  if (!HAS_BC) {
    openLeaderEventSource();
    return;
  }
  clearTimeout(sseContendTimer);
  sseContendTimer = 0;
  clearTimeout(sseReconnectWaitTimer);
  sseReconnectWaitTimer = 0;
  sseIsLeader = true;
  sseLeaderKnown = true;
  sseLastLeaderHbAt = Date.now();
  writeSseLease(sseLastLeaderHbAt);
  broadcastLeaderState();
  openLeaderEventSource();
}

function applyPeerConnState(msg) {
  const prevConn = S.conn;
  const prevRest = S.restarting;
  if (msg.conn) S.conn = msg.conn;
  if (typeof msg.lastSseAt === 'number' && msg.lastSseAt > 0) S.lastSseAt = msg.lastSseAt;
  if (typeof msg.restarting === 'boolean') S.restarting = msg.restarting;
  if (S.conn === 'live' && !S.restarting) {
    S.healthFails = 0;
    S.retry = 0;
    stopFastRecovery();
  }
  if (prevConn !== S.conn || prevRest !== S.restarting) APP.schedulePassive();
}

function contendForLeadership({ immediate = false } = {}) {
  if (!HAS_BC) {
    openLeaderEventSource();
    return;
  }
  if (sseIsLeader) {
    broadcastLeaderState();
    return;
  }
  const now = Date.now();
  const lease = readSseLease();
  if (isLeaseValid(lease, now) && lease.id !== TAB_ID) {
    // Active lease belongs to another tab; stay follower and ask leader for state.
    sseLeaderKnown = true;
    sseLastLeaderHbAt = Math.max(sseLastLeaderHbAt, lease.ts);
    postSseMux({ kind: 'hello', id: TAB_ID });
    return;
  }
  if (!immediate) {
    if (sseContendTimer) return;
    if (sseBestContender && (now - sseBestContender.ts) < 400 && shouldYieldToPeer(sseBestContender.id, sseBestContender.visible)) {
      return;
    }
  }
  clearTimeout(sseContendTimer);
  contendingStartedAt = now;
  postSseMux({
    kind: 'claim',
    id: TAB_ID,
    ts: now,
    visible: !document.hidden,
  });
  const delay = immediate
    ? (document.hidden ? SSE_HIDDEN_CONTEND_DELAY_MS : 0)
    : (document.hidden ? SSE_HIDDEN_CONTEND_DELAY_MS : SSE_VISIBLE_CONTEND_MS);
  if (delay === 0) {
    becomeLeaderAndConnect();
  } else {
    sseContendTimer = setTimeout(() => {
      sseContendTimer = 0;
      const tNow = Date.now();
      const latestLease = readSseLease();
      if (isLeaseValid(latestLease, tNow) && latestLease.id !== TAB_ID) {
        sseLeaderKnown = true;
        return;
      }
      if (sseBestContender && (tNow - sseBestContender.ts) < 400 && shouldYieldToPeer(sseBestContender.id, sseBestContender.visible)) {
        return;
      }
      becomeLeaderAndConnect();
    }, delay);
  }
}

function handleSseMuxMessage(ev) {
  const msg = ev?.data;
  if (!msg || typeof msg !== 'object') return;
  if (msg.id && msg.id === TAB_ID && msg.kind !== 'sse') return;
  const now = Date.now();

  switch (msg.kind) {
    case 'sse': {
      if (sseIsLeader) return;
      S.lastSseAt = now;
      sseLastLeaderHbAt = now;
      sseLeaderKnown = true;
      sseBestContender = null;
      if (S.conn !== 'live') {
        S.conn = 'live';
        S.restarting = false;
        S.healthFails = 0;
        stopFastRecovery();
        APP.schedulePassive();
      }
      handleEvent(msg.type, msg.data);
      return;
    }
    case 'conn': {
      if (sseIsLeader) return;
      sseLeaderKnown = true;
      sseLastLeaderHbAt = now;
      sseBestContender = null;
      clearTimeout(sseReconnectWaitTimer);
      sseReconnectWaitTimer = 0;
      applyPeerConnState(msg);
      return;
    }
    case 'leader_hb': {
      if (sseIsLeader) {
        if (shouldYieldToPeer(msg.id, msg.visible)) {
          stepDownAsLeader({ clearLease: false });
          sseLeaderKnown = true;
          sseLastLeaderHbAt = now;
          sseBestContender = null;
          applyPeerConnState(msg);
        } else {
          broadcastLeaderState();
        }
        return;
      }
      sseLeaderKnown = true;
      sseLastLeaderHbAt = now;
      sseBestContender = null;
      clearTimeout(sseContendTimer);
      sseContendTimer = 0;
      clearTimeout(sseReconnectWaitTimer);
      sseReconnectWaitTimer = 0;
      applyPeerConnState(msg);
      return;
    }
    case 'claim': {
      if (sseIsLeader) {
        if (shouldYieldToPeer(msg.id, msg.visible)) {
          stepDownAsLeader({ clearLease: false });
          sseLeaderKnown = true;
          sseLastLeaderHbAt = now;
          sseBestContender = { id: msg.id, visible: Boolean(msg.visible), ts: now };
          APP.schedulePassive();
        } else {
          // Assert active leadership to contender.
          broadcastLeaderState();
        }
        return;
      }
      if (shouldYieldToPeer(msg.id, msg.visible)) {
        if (!sseBestContender || (now - sseBestContender.ts) >= 400 || shouldYieldToPeer(msg.id, msg.visible)) {
          sseBestContender = { id: msg.id, visible: Boolean(msg.visible), ts: now };
        }
        clearTimeout(sseContendTimer);
        sseContendTimer = 0;
        sseLeaderKnown = true;
        sseLastLeaderHbAt = now;
      }
      return;
    }
    case 'surrender': {
      if (sseIsLeader) return;
      sseLeaderKnown = false;
      sseLastLeaderHbAt = 0;
      sseBestContender = null;
      contendForLeadership();
      return;
    }
    case 'hello': {
      if (sseIsLeader) {
        broadcastLeaderState();
      }
      return;
    }
    case 'reconnect': {
      if (!sseIsLeader) return;
      broadcastLeaderState();
      if (
        msg.force
        || S.conn !== 'live'
        || !S.es
        || S.es.readyState !== EventSource.OPEN
        || (S.lastSseAt > 0 && (now - S.lastSseAt) > 15000)
      ) {
        openLeaderEventSource();
      }
      return;
    }
    case 'session_seen': {
      if (msg.id !== TAB_ID && typeof onSessionSeenBroadcast === 'function' && msg.sid) {
        onSessionSeenBroadcast(String(msg.sid), Number(msg.state_since_ms) || 0);
      }
      return;
    }
    default:
      return;
  }
}

function ensureSseMuxInitialized() {
  if (!sseLifecycleBound) {
    sseLifecycleBound = true;
    if (HAS_BC) {
      const onUnload = () => {
        if (sseIsLeader) {
          stepDownAsLeader({ clearLease: true });
          postSseMux({ kind: 'surrender', id: TAB_ID });
        }
      };
      window.addEventListener('pagehide', onUnload);
      window.addEventListener('beforeunload', onUnload);
      window.addEventListener('pageshow', (ev) => {
        if (ev?.persisted) checkSseLeadership();
      });
      window.addEventListener('storage', (ev) => {
        if (ev?.key !== SSE_LEASE_KEY) return;
        if (!ev.newValue && !sseIsLeader) {
          if (sseContendTimer) return;
          const now = Date.now();
          if (sseBestContender && (now - sseBestContender.ts) < 400) return;
          sseLeaderKnown = false;
          contendForLeadership();
        }
      });
    } else {
      document.addEventListener('visibilitychange', () => {
        if (document.hidden) {
          clearTimeout(sseHiddenCloseTimer);
          sseHiddenCloseTimer = setTimeout(() => {
            sseHiddenCloseTimer = 0;
            if (!document.hidden || HAS_BC) return;
            clearTimeout(S.reconnectTimer);
            S.reconnectTimer = 0;
            if (S.es) {
              S.es.close();
              S.es = null;
            }
            if (S.conn !== 'down') {
              S.conn = 'down';
              APP.schedulePassive();
            }
          }, SSE_NO_BC_HIDDEN_CLOSE_MS);
        } else {
          clearTimeout(sseHiddenCloseTimer);
          sseHiddenCloseTimer = 0;
          if (!S.es || S.conn !== 'live') {
            openLeaderEventSource();
          }
        }
      });
    }
  }

  if (HAS_BC && !sseChannel) {
    sseChannel = new BroadcastChannel(SSE_CHAN_NAME);
    sseChannel.onmessage = handleSseMuxMessage;
    sseHbTimer = setInterval(() => {
      const now = Date.now();
      if (sseIsLeader) {
        broadcastLeaderState();
        return;
      }
      if (sseContendTimer && (now - contendingStartedAt) > SSE_LEASE_TTL_MS) {
        clearTimeout(sseContendTimer);
        sseContendTimer = 0;
      }
      const lease = readSseLease();
      const leaseAlive = isLeaseValid(lease, now);
      const hbAlive = sseLeaderKnown && (now - sseLastLeaderHbAt) <= SSE_LEASE_TTL_MS;
      if (!leaseAlive && !hbAlive) {
        sseLeaderKnown = false;
        contendForLeadership();
      }
    }, SSE_HB_MS);
  }
}

export function checkSseLeadership() {
  ensureSseMuxInitialized();
  if (pendingFullReloadOnVisible && !document.hidden) {
    pendingFullReloadOnVisible = false;
    loadAll();
  }
  if (!HAS_BC) {
    clearTimeout(sseHiddenCloseTimer);
    sseHiddenCloseTimer = 0;
    if (!document.hidden && (!S.es || S.conn !== 'live')) {
      openLeaderEventSource();
    }
    return;
  }
  const now = Date.now();
  if (sseIsLeader) {
    broadcastLeaderState();
    if (!S.es || S.es.readyState === EventSource.CLOSED) {
      openLeaderEventSource();
    }
    return;
  }
  const lease = readSseLease();
  const leaseAlive = isLeaseValid(lease, now);
  const hbAlive = sseLeaderKnown && (now - sseLastLeaderHbAt) <= SSE_LEASE_TTL_MS;
  if (!leaseAlive && !hbAlive) {
    contendForLeadership();
  } else {
    postSseMux({ kind: 'hello', id: TAB_ID });
  }
}

export function reloadForUpdate() {
  if (uiReloading) return;
  if (typeof location === 'undefined' || typeof location.reload !== 'function') return;
  uiReloading = true;
  if (S.uiUpdateHash) S.uiHash = S.uiUpdateHash;
  S.uiUpdateAvailable = false;
  location.reload();
}

function checkUiHash(nextHash) {
  if (typeof nextHash !== 'string' || !nextHash) return false;
  if (!S.uiHash) {
    S.uiHash = nextHash;
    return false;
  }
  if (S.uiHash === nextHash) {
    if (S.uiUpdateAvailable) {
      S.uiUpdateAvailable = false;
      S.uiUpdateHash = '';
      APP.schedule();
    }
    return false;
  }
  S.uiUpdateHash = nextHash;
  const hasDraft = Boolean(UI.wsShell?.comp?.ta?.value?.trim())
    || ((UI.attachments.get(UI.selSession) || []).length > 0);
  const hasOverlay = Boolean(UI.modal || UI.drawer);
  if (!hasDraft && !hasOverlay && S.loaded && typeof location !== 'undefined' && typeof location.reload === 'function') {
    reloadForUpdate();
    return true;
  }
  S.uiUpdateAvailable = true;
  APP.schedule();
  if (uiUpdateNotifiedHash !== nextHash) {
    uiUpdateNotifiedHash = nextHash;
    toast(L('发现新版本，随时可点击刷新', 'New version ready — tap to reload'), 'info', {
      actionLabel: L('立即刷新', 'Reload'),
      onAction: () => reloadForUpdate(),
      durationMs: 12000,
    });
  }
  return false;
}

function stopFastRecovery() {
  if (recoveryTimer) {
    clearTimeout(recoveryTimer);
    recoveryTimer = 0;
  }
  recoveryAttempt = 0;
  restartingSince = 0;
}

async function fastRecoveryTick() {
  recoveryTimer = 0;
  if (document.hidden && (!isSseLeader() || S.loaded)) return;
  if (S.conn === 'live' && !S.restarting && S.healthFails === 0) {
    stopFastRecovery();
    return;
  }
  await pollHealth({ fromRecovery: true });
  if (uiReloading) return;
  if (S.conn !== 'live' || S.restarting || S.healthFails > 0) {
    if (S.restarting && restartingSince && (Date.now() - restartingSince) > 15000) {
      S.restarting = false;
      APP.schedule();
    }
    recoveryAttempt += 1;
    const wait = RECONNECT_STEPS_MS[Math.min(recoveryAttempt, RECONNECT_STEPS_MS.length - 1)] || 6000;
    recoveryTimer = setTimeout(fastRecoveryTick, wait);
  } else {
    stopFastRecovery();
  }
}

function startFastRecovery({ restarting = false } = {}) {
  if (restarting) {
    S.restarting = true;
    restartingSince = restartingSince || Date.now();
    recoveryAttempt = 0;
    if (recoveryTimer) {
      clearTimeout(recoveryTimer);
      recoveryTimer = 0;
    }
  } else if (recoveryTimer) {
    return;
  }
  const wait = restarting
    ? 150
    : (RECONNECT_STEPS_MS[Math.min(recoveryAttempt, RECONNECT_STEPS_MS.length - 1)] || 6000);
  recoveryTimer = setTimeout(fastRecoveryTick, wait);
}

const PREFETCH_FRESH_MS = 15000;
const SWITCH_FRESH_MS = 2500;
const PREFETCH_COALESCE_MS = 5000;

function isHostOffline(hostId) {
  if (!hostId || hostId === 'local') return false;
  return S.hosts.get(hostId)?.status === 'offline';
}

export function isTmuxSessionsLoading(hostId = 'local') {
  const hid = (hostId && String(hostId).trim()) || 'local';
  return tmuxSessInFlight.has(hid);
}

export function isSessionOutputFresh(s, maxAgeMs = PREFETCH_FRESH_MS) {
  if (!s || !s.session_id) return true;
  const now = Date.now();
  if (s.agent === 'shell' || UI.outputMode === 'raw') {
    if (!s.pane) return true;
    const pv = S.previews.get(pvKeyOf(s.pane));
    return Boolean(pv?.state === 'ok' && !pv.staleErr && pv.updatedMs && (now - pv.updatedMs) < maxAgeMs);
  }
  const tr = S.transcripts.get(s.session_id);
  if (tr?.state === 'ok' && !tr.staleErr && tr.updatedMs && (now - tr.updatedMs) < maxAgeMs) {
    return true;
  }
  if (tr?.unsupported && s.pane) {
    const pv = S.previews.get(pvKeyOf(s.pane));
    return Boolean(pv?.state === 'ok' && !pv.staleErr && pv.updatedMs && (now - pv.updatedMs) < maxAgeMs);
  }
  return false;
}

export function prefetchSessionOutput(s) {
  if (!s || !s.session_id || s.state === 'ended') return false;
  if (s.session_id === currentSession()?.session_id) return false;
  if (isHostOffline(hostOf(s))) return false;
  if (isSessionOutputFresh(s, PREFETCH_FRESH_MS)) return false;
  loadSessionOutput(s, { silent: true, prefetch: true });
  return true;
}

export function loadSessionOutput(s, { silent = false, forcePreview = false, prefetch = false, force = false } = {}) {
  if (!s) return;
  if ((silent || prefetch) && isHostOffline(hostOf(s))) return;
  if (s.agent !== 'shell') loadTranscript(s.session_id, { silent, prefetch, force });
  if (!s.pane) return;
  const pvMode = pvModeOf(s.pane);
  if (prefetch && !forcePreview && s.agent !== 'shell' && UI.outputMode !== 'raw') {
    const tr = S.transcripts.get(s.session_id);
    const needsAlertTail = ['error', 'needs_permission', 'needs_input'].includes(s.state);
    if (!needsAlertTail && !tr?.unsupported) return;
  }
  if (silent && !forcePreview && s.agent !== 'shell' && UI.outputMode !== 'raw') {
    const tr = S.transcripts.get(s.session_id);
    const tailOpen = UI.open.has(`tail:${s.session_id}`) || Boolean($('details.live-tail')?.open);
    if (!sessionNeedsLiveTail(s, tr) && !tailOpen) return;
  }
  // Never clobber full-history or upward-paginated terminal views during background silent polls.
  const existingPv = S.previews.get(pvKeyOf(s.pane, pvMode));
  if ((silent || prefetch) && !forcePreview && (pvMode === 'all' || existingPv?.paginated)) return;
  loadPreview(s.pane, { mode: pvMode, silent, prefetch, force });
}

export async function loadTranscript(sessionId, { silent = false, limit, all = false, prefetch = false, force = false, forceBypassEtag = false } = {}) {
  if (!sessionId) return;
  if ((silent || prefetch) && !force && trInFlight.has(sessionId)) {
    if (!prefetch) trPendingRefetch.add(sessionId);
    return;
  }
  const prev = S.transcripts.get(sessionId);
  if (prev?.unsupported) return;
  if (!force && !all && !limit && !prefetch) {
    const pfAt = trPrefetchInFlight.get(sessionId);
    if (pfAt && trInFlight.has(sessionId) && (Date.now() - pfAt) < PREFETCH_COALESCE_MS) {
      if (!prev) {
        setTranscriptEntry(sessionId, {
          state: 'loading',
          source: 'none',
          messages: [],
          hasMore: false,
          totalMessages: 0,
          startSeq: 0,
          nextBefore: null,
          explicitAll: false,
          loadedAll: false,
          autoPollPaused: false,
          latestTotalMessages: null,
          limit: TRANSCRIPT_LIMIT,
          hash: '',
          staleErr: null,
          updatedMs: 0,
        });
        if (!silent) APP.schedule();
      }
      return;
    }
    if (!silent && S.conn === 'live' && prev?._fromPrefetch && prev?.state === 'ok' && !prev.staleErr && !prev.autoPollPaused && prev.updatedMs && (Date.now() - prev.updatedMs) < SWITCH_FRESH_MS) {
      prev._fromPrefetch = false;
      APP.updateOutputClock(sessionId);
      APP.rerender();
      return;
    }
    if (!silent && prev?.state === 'ok' && UI.view === 'workspace' && UI.selSession === sessionId) {
      APP.rerender();
    }
  }
  // Never re-fetch `all=1` megabytes on background silent polling!
  // When user already loaded expanded/full history, silent polls fetch only a lightweight tail
  // (`limit=60`) and splice incremental updates onto the loaded prefix without rebuilding history.
  const prevExpanded = prev?.state === 'ok'
    && prev.source === 'transcript'
    && (prev.explicitAll || (prev.messages?.length || 0) > TRANSCRIPT_LIMIT);
  if (silent && !all && prevExpanded && prev.autoPollPaused) return;
  const incrementalTail = !all && !limit && prevExpanded && !prev.autoPollPaused;
  const effectiveAll = Boolean(all) || (!silent && !limit && prevExpanded && prev.autoPollPaused);
  const lim = effectiveAll
    ? undefined
    : (incrementalTail
      ? TRANSCRIPT_LIMIT
      : (limit || Math.min(Math.max(trLimitOf(sessionId), TRANSCRIPT_LIMIT), COMPACT_TRANSCRIPT_THRESHOLD)));
  const seq = (trReqSeq.get(sessionId) || 0) + 1;
  trReqSeq.set(sessionId, seq);
  trInFlight.add(sessionId);
  trPendingRefetch.delete(sessionId);
  if (prefetch) trPrefetchInFlight.set(sessionId, Date.now());
  else trPrefetchInFlight.delete(sessionId);
  if (!prev && !prefetch) {
    setTranscriptEntry(sessionId, {
      state: 'loading',
      source: 'none',
      messages: [],
      hasMore: false,
      totalMessages: 0,
      startSeq: 0,
      nextBefore: null,
      explicitAll: effectiveAll,
      loadedAll: effectiveAll,
      autoPollPaused: false,
      latestTotalMessages: null,
      limit: lim || TRANSCRIPT_LIMIT,
      hash: '',
      staleErr: null,
      updatedMs: 0,
    });
    if (!silent) APP.schedule();
  }
  if (!prefetch) {
    trAbortCtrls.get(sessionId)?.abort();
  }
  const reqAbort = !prefetch ? new AbortController() : null;
  if (reqAbort) trAbortCtrls.set(sessionId, reqAbort);
  try {
    const q = effectiveAll ? { all: 1 } : { limit: lim };
    if (force || forceBypassEtag) invalidateTranscriptEtag(sessionId);
    const sendIfNoneMatch = Boolean(silent && !force && !forceBypassEtag && prev?.state === 'ok');
    const reqOpts = {
      ...(reqAbort ? { signal: reqAbort.signal } : {}),
      useEtag: true,
      forceBypassEtag: !sendIfNoneMatch,
    };
    const data = await api('GET', `/api/sessions/${enc(sessionId)}/transcript${qs(q)}`, undefined, reqOpts);
    if (trReqSeq.get(sessionId) !== seq) return;
    if (data === NOT_MODIFIED) {
      if (prev) {
        prev.updatedMs = Date.now();
        prev.staleErr = null;
      }
      if (currentSession()?.session_id === sessionId) APP.updateOutputClock(sessionId);
      return;
    }
    const latestPrev = S.transcripts.get(sessionId) || prev;
    const msgs = Array.isArray(data?.messages) ? data.messages : [];
    const rawLinkedDocs = Array.isArray(data?.linked_docs)
      ? data.linked_docs
      : (Array.isArray(data?.feishu_docs) ? data.feishu_docs : null);
    const hasServerLinkedDocs = Array.isArray(rawLinkedDocs);
    const linkedDocs = hasServerLinkedDocs ? rawLinkedDocs : [];
    const hasServerUserPrompts = Array.isArray(data?.user_prompts);
    const userPrompts = hasServerUserPrompts ? data.user_prompts : null;
    const source = data?.source === 'transcript' && msgs.length > 0 ? 'transcript' : 'none';
    const hasMore = Boolean(data?.has_more);
    const totalMessages = Number.isFinite(data?.total_messages) ? data.total_messages : msgs.length;
    const startSeq = Number.isFinite(data?.start_seq) ? data.start_seq : Math.max(0, totalMessages - msgs.length);
    const nextBefore = Number.isFinite(data?.next_before) ? data.next_before : (hasMore ? startSeq : null);
    const now = Date.now();
    scheduleDocTitleRefetch(sessionId, linkedDocs);
    const liveTail = typeof data?.live_tail === 'string' ? data.live_tail : latestPrev?.live_tail;
    const liveTailUpdatedMs = typeof data?.live_tail === 'string' ? now : (latestPrev?.liveTailUpdatedMs || 0);
    if (typeof data?.live_tail === 'string') setLiveTailEntry(sessionId, data.live_tail, now);
    const isActive = currentSession()?.session_id === sessionId;

    if (data?.metrics && S.sessions.has(sessionId)) {
      const cur = S.sessions.get(sessionId);
      if (JSON.stringify(cur.metrics || null) !== JSON.stringify(data.metrics)) {
        S.sessions.set(sessionId, { ...cur, metrics: data.metrics });
        bumpSessionsRev();
        APP.patchTelemetryStrip(sessionId);
      }
    }

    if (incrementalTail && prev && source === 'transcript') {
      const prevStart = Number.isFinite(prev.startSeq) ? prev.startSeq : 0;
      const prevEnd = prevStart + prev.messages.length;
      if (startSeq >= prevStart && startSeq <= prevEnd) {
        const prefixLen = startSeq - prevStart;
        let same = prev.totalMessages === totalMessages
          && prev.messages.length === prefixLen + msgs.length;
        if (same) {
          for (let i = 0; i < msgs.length; i++) {
            if (hashMessage(prev.messages[prefixLen + i]) !== hashMessage(msgs[i])) {
              same = false;
              break;
            }
          }
        }
        if (same) {
          const hadStale = Boolean(prev.staleErr);
          const tailChanged = typeof data?.live_tail === 'string' && data.live_tail !== prev.live_tail;
          const nextDocs = hasServerLinkedDocs ? linkedDocs : (prev.linkedDocs || []);
          const docsChanged = linkedDocsSig(prev.linkedDocs) !== linkedDocsSig(nextDocs)
            || Boolean(prev.hasServerLinkedDocs) !== hasServerLinkedDocs
            || (hasServerLinkedDocs && prev.linkedDocsBaseLen !== totalMessages);
          const nextPrompts = hasServerUserPrompts ? userPrompts : (prev.userPrompts || null);
          const promptsChanged = (prev.userPrompts?.length || 0) !== (nextPrompts?.length || 0)
            || (nextPrompts?.at(-1)?.seq ?? -1) !== (prev.userPrompts?.at(-1)?.seq ?? -1);
          prev.updatedMs = now;
          prev.staleErr = null;
          prev.linkedDocs = nextDocs;
          prev.userPrompts = nextPrompts;
          prev.hasServerLinkedDocs = hasServerLinkedDocs;
          if (hasServerLinkedDocs) prev.linkedDocsBaseLen = totalMessages;
          if (typeof data?.live_tail === 'string') {
            prev.live_tail = liveTail;
            prev.liveTailUpdatedMs = liveTailUpdatedMs;
          }
          const optChanged = reconcileOptimisticTurns(sessionId, prev);
          if (hadStale || optChanged || tailChanged || docsChanged || promptsChanged) {
            if (!prefetch || isActive) APP.notifyOutputUpdated(sessionId);
          } else if (isActive) {
            APP.updateOutputClock(sessionId);
          }
          if (!silent && !prefetch) APP.schedule();
          return;
        }
        const merged = [...prev.messages.slice(0, prefixLen), ...msgs];
        const mergedHasMore = prevStart > 0;
        const mergedTotal = Math.max(totalMessages, prevStart + merged.length);
        const nextHash = hashTranscriptPayload(source, prevStart, mergedTotal, mergedHasMore, merged);
        const nextEntry = {
          ...prev,
          state: 'ok',
          source,
          transcriptPath: data?.transcript_path || prev.transcriptPath || null,
          messages: merged,
          linkedDocs: hasServerLinkedDocs ? linkedDocs : (prev.linkedDocs || []),
          userPrompts: hasServerUserPrompts ? userPrompts : (prev.userPrompts || null),
          hasServerLinkedDocs: hasServerLinkedDocs || Boolean(prev.hasServerLinkedDocs),
          linkedDocsBaseLen: hasServerLinkedDocs ? totalMessages : (prev.linkedDocsBaseLen ?? null),
          hasMore: mergedHasMore,
          totalMessages: mergedTotal,
          startSeq: prevStart,
          nextBefore: mergedHasMore ? prevStart : null,
          explicitAll: Boolean(prev.explicitAll),
          loadedAll: !mergedHasMore,
          autoPollPaused: false,
          latestTotalMessages: null,
          limit: merged.length,
          hash: nextHash,
          live_tail: liveTail,
          liveTailUpdatedMs,
          updatedMs: now,
          err: null,
          staleErr: null,
        };
        setTranscriptEntry(sessionId, nextEntry);
        reconcileOptimisticTurns(sessionId, nextEntry);
        if (!prefetch || isActive) APP.notifyOutputUpdated(sessionId);
        return;
      }
      if (silent && totalMessages >= prev.totalMessages) {
        // Larger gap than one 60-message tail while reviewing expanded/full history:
        // pause silent auto-refresh instead of silently downloading `all=1` or clobbering scrollback.
        setTranscriptEntry(sessionId, {
          ...prev,
          autoPollPaused: true,
          latestTotalMessages: totalMessages,
          staleErr: null,
          updatedMs: now,
        });
        if (!prefetch || isActive) APP.notifyOutputUpdated(sessionId);
        return;
      }
    }

    const nextHash = hashTranscriptPayload(source, startSeq, totalMessages, hasMore, msgs);
    const docsChanged = linkedDocsSig(latestPrev?.linkedDocs) !== linkedDocsSig(linkedDocs);
    const promptsChanged = (latestPrev?.userPrompts?.length || 0) !== (userPrompts?.length || 0)
      || (userPrompts?.at(-1)?.seq ?? -1) !== (latestPrev?.userPrompts?.at(-1)?.seq ?? -1);
    const changed = !latestPrev || latestPrev.state !== 'ok' || latestPrev.hash !== nextHash || docsChanged || promptsChanged || Boolean(latestPrev.autoPollPaused) || Boolean(latestPrev.staleErr);
    const nextEntry = {
      state: 'ok',
      source,
      transcriptPath: data?.transcript_path || null,
      messages: msgs,
      linkedDocs,
      userPrompts,
      hasServerLinkedDocs,
      linkedDocsBaseLen: hasServerLinkedDocs ? totalMessages : null,
      hasMore,
      totalMessages,
      startSeq,
      nextBefore,
      explicitAll: effectiveAll,
      loadedAll: !hasMore,
      autoPollPaused: false,
      latestTotalMessages: null,
      limit: lim || msgs.length,
      hash: nextHash,
      live_tail: liveTail,
      liveTailUpdatedMs,
      _fromPrefetch: Boolean(prefetch),
      updatedMs: now,
      err: null,
      staleErr: null,
    };
    setTranscriptEntry(sessionId, nextEntry);
    const optChanged = reconcileOptimisticTurns(sessionId, nextEntry);
    // If a single multi-step CoT/tool turn exceeded the initial 60-message tail window so the
    // loaded tail contains zero real user prompts, automatically backfill back to the latest user
    // prompt (when within 200 steps) so the active turn's question card is visible right above its steps.
    if (
      !prefetch
      && !effectiveAll
      && hasMore
      && Array.isArray(userPrompts)
      && userPrompts.length > 0
      && !msgs.some((m) => m?.role === 'user' && !isSystemWakePrompt(m))
    ) {
      const lastPromptSeq = userPrompts[userPrompts.length - 1]?.seq;
      if (Number.isFinite(lastPromptSeq) && lastPromptSeq < startSeq && (startSeq - lastPromptSeq) <= 200) {
        const needStep = (startSeq - lastPromptSeq) + 2;
        queueMicrotask(() => {
          const curTr = S.transcripts.get(sessionId);
          if (currentSession()?.session_id === sessionId && curTr?.hasMore && (curTr.startSeq || 0) > lastPromptSeq) {
            loadEarlierTranscript(sessionId, needStep);
          }
        });
      }
    }
    if (changed || optChanged) {
      if (!prefetch || isActive) APP.notifyOutputUpdated(sessionId);
    } else {
      if (UI.loadingEarlierSid === sessionId) UI.loadingEarlierSid = null;
      if (isActive) APP.updateOutputClock(sessionId);
      if (!silent && !prefetch) APP.schedule();
    }
  } catch (e) {
    if (e?.code === 'aborted' || e?.name === 'AbortError') return;
    if (trReqSeq.get(sessionId) !== seq) return;
    if (UI.loadingEarlierSid === sessionId) UI.loadingEarlierSid = null;
    const isActive = currentSession()?.session_id === sessionId;
    if (prefetch && !isActive) return;
    if (e instanceof ApiError && e.status === 405) {
      setTranscriptEntry(sessionId, {
        state: 'ok', source: 'none', messages: [], hasMore: false, totalMessages: 0, startSeq: 0, nextBefore: null,
        explicitAll: false, loadedAll: true, autoPollPaused: false, latestTotalMessages: null,
        limit: TRANSCRIPT_LIMIT, hash: 'none', staleErr: null, updatedMs: Date.now(), unsupported: true,
      });
      if (!prev || prev.state === 'loading') APP.notifyOutputUpdated(sessionId);
      return;
    }
    const errMsg = errText(e);
    if (silent && prev?.state === 'ok' && ((prev.messages?.length || 0) > 0 || prev.source === 'transcript')) {
      const changed = prev.staleErr !== errMsg;
      setTranscriptEntry(sessionId, {
        ...prev,
        staleErr: errMsg,
        updatedMs: Date.now(),
      });
      if (changed) APP.notifyOutputUpdated(sessionId);
      return;
    }
    const changed = !prev || prev.state !== 'err' || prev.err !== errMsg;
    setTranscriptEntry(sessionId, {
      ...(prev || { source: 'none', messages: [], hasMore: false, totalMessages: 0, startSeq: 0, nextBefore: null, explicitAll: false, autoPollPaused: false, latestTotalMessages: null, limit: TRANSCRIPT_LIMIT, hash: '' }),
      state: 'err',
      err: errMsg,
      staleErr: null,
      updatedMs: Date.now(),
    });
    if (changed) APP.notifyOutputUpdated(sessionId);
  } finally {
    if (reqAbort && trAbortCtrls.get(sessionId) === reqAbort) trAbortCtrls.delete(sessionId);
    if (trReqSeq.get(sessionId) === seq) {
      trInFlight.delete(sessionId);
      trPrefetchInFlight.delete(sessionId);
      if (trPendingRefetch.delete(sessionId)) {
        queueMicrotask(() => {
          const latest = S.sessions.get(sessionId);
          if (latest && latest.state !== 'ended' && !isHostOffline(hostOf(latest))) {
            loadTranscript(sessionId, { silent: true });
          }
        });
      }
    }
  }
}

/**
 * True cursor pagination: fetch up to `step` messages strictly older than `tr.nextBefore`
 * and prepend them cleanly without re-fetching or losing scroll position.
 */
export async function loadEarlierTranscript(sessionId, step = TRANSCRIPT_PAGE_STEP) {
  const prev = S.transcripts.get(sessionId);
  if (!prev || prev.state !== 'ok' || !prev.hasMore) return;
  const cursor = prev.nextBefore ?? prev.startSeq;
  if (!cursor || cursor <= 0) return;
  UI.loadingEarlierSid = sessionId;
  return act(`trmore:${sessionId}`, async () => {
    const data = await api('GET', `/api/sessions/${enc(sessionId)}/transcript${qs({ before: cursor, limit: step })}`);
    const older = Array.isArray(data?.messages) ? data.messages : [];
    const merged = [...older, ...prev.messages];
    const rawLinkedDocs = Array.isArray(data?.linked_docs)
      ? data.linked_docs
      : (Array.isArray(data?.feishu_docs) ? data.feishu_docs : null);
    const hasServerLinkedDocs = Array.isArray(rawLinkedDocs);
    const linkedDocs = hasServerLinkedDocs ? rawLinkedDocs : (prev.linkedDocs || []);
    const userPrompts = Array.isArray(data?.user_prompts) ? data.user_prompts : (prev.userPrompts || null);
    const hasMore = Boolean(data?.has_more);
    const totalMessages = Number.isFinite(data?.total_messages) ? Math.max(prev.totalMessages, data.total_messages) : merged.length;
    const serverTotal = Number.isFinite(data?.total_messages) ? data.total_messages : totalMessages;
    const startSeq = Number.isFinite(data?.start_seq) ? data.start_seq : Math.max(0, cursor - older.length);
    const nextBefore = Number.isFinite(data?.next_before) ? data.next_before : (hasMore ? startSeq : null);
    const nextHash = hashTranscriptPayload(prev.source, startSeq, totalMessages, hasMore, merged);
    UI.trLimit.set(sessionId, merged.length);
    setTranscriptEntry(sessionId, {
      ...prev,
      messages: merged,
      linkedDocs,
      userPrompts,
      hasServerLinkedDocs: hasServerLinkedDocs || Boolean(prev.hasServerLinkedDocs),
      linkedDocsBaseLen: hasServerLinkedDocs ? serverTotal : (prev.linkedDocsBaseLen ?? null),
      hasMore,
      totalMessages,
      startSeq,
      nextBefore,
      explicitAll: prev.explicitAll || !hasMore,
      loadedAll: !hasMore,
      autoPollPaused: false,
      latestTotalMessages: null,
      limit: merged.length,
      hash: nextHash,
      staleErr: null,
      updatedMs: Date.now(),
    });
    APP.notifyOutputUpdated(sessionId);
  });
}

export async function loadAllTranscript(sessionId) {
  UI.loadingEarlierSid = sessionId;
  return act(`trall:${sessionId}`, () => loadTranscript(sessionId, { silent: false, all: true }));
}

export async function loadPreview(paneId, { lines, mode, silent = false, prefetch = false, force = false } = {}) {
  if (!paneId) return;
  const effMode = mode !== undefined ? mode : (lines !== undefined ? lines : pvModeOf(paneId));
  const isAll = effMode === 'all';
  const key = pvKeyOf(paneId, effMode);
  if ((silent || prefetch) && !force && pvInFlight.has(key)) {
    if (!prefetch) pvPendingRefetch.set(key, { paneId, mode: effMode });
    return;
  }
  const prev = S.previews.get(key);
  if (!force && !prefetch && !isAll) {
    const pfAt = pvPrefetchInFlight.get(key);
    if (pfAt && pvInFlight.has(key) && (Date.now() - pfAt) < PREFETCH_COALESCE_MS) {
      if (!prev) {
        setPreviewEntry(key, {
          state: 'loading',
          text: '',
          hash: '',
          totalLines: 0,
          startLine: 0,
          hasMore: false,
          nextBeforeLine: null,
          truncated: false,
          paginated: false,
          staleErr: null,
          updatedMs: 0,
        });
        if (!silent) APP.schedule();
      }
      return;
    }
    if (!silent && S.conn === 'live' && prev?._fromPrefetch && prev?.state === 'ok' && !prev.staleErr && !prev.paginated && prev.updatedMs && (Date.now() - prev.updatedMs) < SWITCH_FRESH_MS) {
      prev._fromPrefetch = false;
      const cur = currentSession();
      if (effMode === pvModeOf(paneId) && cur?.pane === paneId) APP.updateOutputClock(cur.session_id);
      APP.rerender();
      return;
    }
    if (!silent && prev?.state === 'ok' && UI.view === 'workspace' && currentSession()?.pane === paneId) {
      APP.rerender();
    }
  }
  const seq = (pvReqSeq.get(key) || 0) + 1;
  pvReqSeq.set(key, seq);
  pvInFlight.add(key);
  pvPendingRefetch.delete(key);
  if (prefetch) pvPrefetchInFlight.set(key, Date.now());
  else pvPrefetchInFlight.delete(key);
  if (!prev && !prefetch) {
    setPreviewEntry(key, {
      state: 'loading',
      text: '',
      hash: '',
      totalLines: 0,
      startLine: 0,
      hasMore: false,
      nextBeforeLine: null,
      truncated: false,
      paginated: false,
      staleErr: null,
      updatedMs: 0,
    });
    if (!silent) APP.schedule();
  }
  if (!prefetch) {
    pvAbortCtrls.get(key)?.abort();
  }
  const reqAbort = !prefetch ? new AbortController() : null;
  if (reqAbort) pvAbortCtrls.set(key, reqAbort);
  try {
    const query = isAll ? { all: 1 } : { lines: Number(effMode) || PREVIEW_LINES };
    const data = await api('GET', `/api/panes/${enc(paneId)}/preview${qs(query)}`, undefined, reqAbort ? { signal: reqAbort.signal } : {});
    if (pvReqSeq.get(key) !== seq) return;
    const latestPrev = S.previews.get(key) || prev;
    const text = data?.text ?? '';
    const totalLines = Number.isFinite(data?.total_lines) ? data.total_lines : (text ? text.split('\n').length : 0);
    const startLine = Number.isFinite(data?.start_line) ? data.start_line : 0;
    const hasMore = Boolean(data?.has_more);
    const nextBeforeLine = Number.isFinite(data?.next_before_line) ? data.next_before_line : (hasMore ? startLine : null);
    const truncated = Boolean(data?.truncated);
    const paneWidth = Number.isFinite(data?.pane_width) && data.pane_width > 0 ? data.pane_width : null;
    const paneHeight = Number.isFinite(data?.pane_height) && data.pane_height > 0 ? data.pane_height : null;
    const canResize = typeof data?.can_resize === 'boolean' ? data.can_resize : null;
    const nextHash = hashStr(`${text}|${startLine}|${totalLines}|${hasMore ? 1 : 0}|${!!data?.in_mode}|${!!data?.dead}|${paneWidth || 0}x${paneHeight || 0}:${canResize === true ? 1 : canResize === false ? 0 : -1}`);
    const changed = !latestPrev || latestPrev.state !== 'ok' || latestPrev.hash !== nextHash || Boolean(latestPrev.staleErr);
    setPreviewEntry(key, {
      state: 'ok',
      updatedMs: Date.now(),
      _fromPrefetch: Boolean(prefetch),
      data,
      text,
      totalLines,
      startLine,
      hasMore,
      nextBeforeLine,
      truncated,
      paneWidth,
      paneHeight,
      canResize,
      paginated: false,
      hash: nextHash,
      err: null,
      staleErr: null,
    });
    if (effMode === pvModeOf(paneId)) {
      const cur = currentSession();
      if (cur?.pane === paneId) {
        if (changed) APP.notifyOutputUpdated(cur.session_id);
        else APP.updateOutputClock(cur.session_id);
      } else if (changed && !prefetch) {
        APP.schedulePassive();
      }
    } else if (changed && !prefetch) {
      APP.schedulePassive();
    }
  } catch (e) {
    if (e?.code === 'aborted' || e?.name === 'AbortError') return;
    if (pvReqSeq.get(key) !== seq) return;
    const cur = currentSession();
    const isActivePane = effMode === pvModeOf(paneId) && cur?.pane === paneId;
    if (prefetch && !isActivePane) return;
    const errMsg = errText(e);
    if (silent && prev?.state === 'ok' && typeof prev.text === 'string' && prev.text.length > 0) {
      const changed = prev.staleErr !== errMsg;
      setPreviewEntry(key, {
        ...prev,
        staleErr: errMsg,
        updatedMs: Date.now(),
      });
      if (changed) {
        if (isActivePane) APP.notifyOutputUpdated(cur.session_id);
        else APP.schedulePassive();
      }
      return;
    }
    const changed = !prev || prev.state !== 'err' || prev.err !== errMsg;
    setPreviewEntry(key, {
      ...(prev || { text: '', hash: '', totalLines: 0, startLine: 0, hasMore: false, nextBeforeLine: null }),
      state: 'err',
      err: errMsg,
      staleErr: null,
      status: e?.status || 0,
      updatedMs: Date.now(),
    });
    if (changed) {
      if (isActivePane) APP.notifyOutputUpdated(cur.session_id);
      else APP.schedulePassive();
    }
  } finally {
    if (reqAbort && pvAbortCtrls.get(key) === reqAbort) pvAbortCtrls.delete(key);
    if (pvReqSeq.get(key) === seq) {
      pvInFlight.delete(key);
      pvPrefetchInFlight.delete(key);
      const pending = pvPendingRefetch.get(key);
      if (pending) {
        pvPendingRefetch.delete(key);
        queueMicrotask(() => {
          const cur = currentSession();
          const owner = (cur?.pane === pending.paneId ? cur : null)
            || [...S.sessions.values()].find((x) => x.pane === pending.paneId && x.state !== 'ended');
          if (owner && isHostOffline(hostOf(owner))) return;
          const activeNeeds = Boolean(cur?.pane === pending.paneId && cur.state !== 'ended' && pvModeOf(cur.pane) === pending.mode);
          const drawerNeeds = Boolean(UI.drawer?.kind === 'terminal' && UI.drawer.pane === pending.paneId && UI.drawerPvLines === pending.mode);
          const inboxNeeds = Boolean(UI.view === 'inbox' && owner && ['needs_permission', 'needs_input'].includes(owner.state) && pvModeOf(owner.pane) === pending.mode);
          if (activeNeeds || drawerNeeds || inboxNeeds) {
            loadPreview(pending.paneId, { mode: pending.mode, silent: true });
          }
        });
      }
    }
  }
}

/**
 * Upward scrollback pagination for terminal view: fetches `step` lines strictly before `nextBeforeLine`
 * and prepends cleanly without resetting scroll position.
 */
export async function loadEarlierPreview(paneId, step = PREVIEW_PAGE_STEP) {
  const mode = pvModeOf(paneId);
  const key = pvKeyOf(paneId, mode);
  const prev = S.previews.get(key);
  if (!prev || prev.state !== 'ok' || !prev.hasMore) return;
  const cursor = prev.nextBeforeLine ?? prev.startLine;
  if (!cursor || cursor <= 0) return;
  UI.loadingEarlierPane = paneId;
  return act(`pvmore:${paneId}`, async () => {
    const data = await api('GET', `/api/panes/${enc(paneId)}/preview${qs({ before_line: cursor, lines: step })}`);
    const olderText = data?.text ?? '';
    const mergedText = olderText && prev.text ? `${olderText}\n${prev.text}` : (olderText || prev.text);
    const startLine = Number.isFinite(data?.start_line) ? data.start_line : 0;
    const hasMore = Boolean(data?.has_more);
    const nextBeforeLine = Number.isFinite(data?.next_before_line) ? data.next_before_line : (hasMore ? startLine : null);
    const totalLines = Number.isFinite(data?.total_lines) ? Math.max(prev.totalLines, data.total_lines) : mergedText.split('\n').length;
    const nextHash = hashStr(`${mergedText}|${startLine}|${totalLines}|${hasMore ? 1 : 0}|${prev.paneWidth || 0}x${prev.paneHeight || 0}`);
    setPreviewEntry(key, {
      ...prev,
      text: mergedText,
      startLine,
      totalLines,
      hasMore,
      nextBeforeLine,
      truncated: prev.truncated || Boolean(data?.truncated),
      paneWidth: (Number.isFinite(data?.pane_width) && data.pane_width > 0 ? data.pane_width : prev.paneWidth) ?? null,
      paneHeight: (Number.isFinite(data?.pane_height) && data.pane_height > 0 ? data.pane_height : prev.paneHeight) ?? null,
      canResize: typeof data?.can_resize === 'boolean' ? data.can_resize : (prev.canResize ?? null),
      paginated: true,
      hash: nextHash,
      staleErr: null,
      updatedMs: Date.now(),
    });
    const cur = currentSession();
    if (cur?.pane === paneId) APP.notifyOutputUpdated(cur.session_id);
    else APP.schedule();
  });
}

export async function resizePaneApi(paneId, cols, rows, { silent = false } = {}) {
  if (!paneId) return null;
  const body = { cols: Math.round(Number(cols) || 140) };
  if (Number.isFinite(rows) && rows > 0) body.rows = Math.round(rows);
  const run = async () => {
    const res = await api('POST', `/api/panes/${enc(paneId)}/resize`, body);
    if (res?.resized) {
      await new Promise((r) => setTimeout(r, 220));
      await loadPreview(paneId, { mode: pvModeOf(paneId), silent: true, force: true });
    }
    return res;
  };
  if (silent) return run();
  return act(`resize:${paneId}`, run, L('已调整终端宽度', 'Terminal width updated'));
}

export async function probeHostApi(hostId) {
  const hid = String(hostId || '').trim();
  if (!hid || hid === 'local') return undefined;
  const busyKey = `probe-host:${hid}`;
  if (UI.busy.has(busyKey)) return undefined;
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const r = await api('POST', `/api/hosts/${enc(hid)}/probe`, {});
    const prev = S.hosts.get(hid);
    const nextStatus = r?.status || prev?.status || 'online';
    const nextRtt = typeof r?.rtt_ms === 'number' && Number.isFinite(r.rtt_ms) ? r.rtt_ms : prev?.rtt_ms;
    const nextSync = typeof r?.sync_ms === 'number' && Number.isFinite(r.sync_ms) ? r.sync_ms : prev?.sync_ms;
    if (prev) {
      S.hosts.set(hid, {
        ...prev,
        status: nextStatus,
        rtt_ms: nextRtt,
        sync_ms: nextSync,
        next_retry_ms: nextStatus === 'online' ? null : (r?.next_retry_ms ?? prev.next_retry_ms),
        retry_paused: Boolean(r?.retry_paused),
        error: nextStatus === 'online' ? null : (r?.error ?? prev.error),
      });
    }
    const hName = hostDisplayName(hid);
    if (nextStatus === 'online') {
      const rttPart = typeof nextRtt === 'number' && Number.isFinite(nextRtt) ? ` (${fmtRtt(nextRtt)})` : '';
      toast(L(`主机 ${hName} 已重连${rttPart}`, `Host ${hName} reconnected${rttPart}`), 'ok');
      syncStateSilent();
      const cur = currentSession();
      if (cur && hostOf(cur) === hid && cur.state !== 'ended') {
        loadSessionOutput(cur, { silent: false });
      }
    } else {
      toast(
        L(`主机 ${hName} 仍为${hostStatusLabel(nextStatus)}状态`, `Host ${hName} is still ${hostStatusLabel(nextStatus)}`),
        'warn',
      );
    }
    return r;
  } catch (e) {
    if (e instanceof ApiError && e.status === 403) {
      toast(L('当前控制台处于只读模式，无法触发主机重连', 'Console is read-only — cannot trigger host reconnect'), 'warn');
    } else {
      toast(L(`主机重连失败：${errText(e)}`, `Host reconnect failed: ${errText(e)}`), 'err');
    }
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function pauseHostRetryApi(hostId) {
  const hid = String(hostId || '').trim();
  if (!hid || hid === 'local') return undefined;
  const busyKey = `pause-host:${hid}`;
  if (UI.busy.has(busyKey)) return undefined;
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const rec = await api('POST', `/api/hosts/${enc(hid)}/pause`, {});
    const prev = S.hosts.get(hid);
    if (rec?.id) {
      S.hosts.set(hid, rec);
    } else if (prev) {
      S.hosts.set(hid, { ...prev, retry_paused: true, next_retry_ms: null });
    }
    const hName = hostDisplayName(hid);
    toast(L(`已停止主机 ${hName} 自动重试`, `Stopped auto-retry for host ${hName}`), 'ok');
    return rec;
  } catch (e) {
    if (e instanceof ApiError && e.status === 403) {
      toast(L('当前控制台处于只读模式，无法停止主机重试', 'Console is read-only — cannot pause host retries'), 'warn');
    } else {
      toast(L(`停止重试失败：${errText(e)}`, `Failed to pause retries: ${errText(e)}`), 'err');
    }
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function loadUsage(days = S.usageDays, { silent = false } = {}) {
  const wantDays = Math.max(1, Math.min(90, Number(days) || 14));
  S.usageDays = wantDays;
  if (!silent || S.usageState === 'idle') {
    S.usageState = 'loading';
    S.usageErr = null;
    APP.schedulePassive();
  }
  try {
    const res = await api('GET', `/api/usage?days=${wantDays}`);
    S.usage = res || null;
    if (res?.today) S.todayUsage = res.today;
    S.usageState = 'ok';
    S.usageErr = null;
    if (res?.daily?.length && !res.daily.some((d) => d.date === S.usageSelDate)) {
      S.usageSelDate = res.today_date || res.daily[res.daily.length - 1].date;
    }
    return res;
  } catch (e) {
    S.usageState = 'err';
    S.usageErr = errText(e);
    return undefined;
  } finally {
    APP.schedulePassive();
  }
}

const QUOTA_AGENT_ORDER = ['agy', 'codex', 'dsh', 'claude'];

function mergeQuotaSnapshot(prevSnap, nextSnap, hostId) {
  const map = new Map();
  for (const r of (prevSnap?.agents || [])) {
    if (r?.agent) map.set(r.agent, r);
  }
  for (const r of (nextSnap?.agents || [])) {
    if (r?.agent) map.set(r.agent, r);
  }
  const agents = [];
  for (const ag of QUOTA_AGENT_ORDER) {
    if (map.has(ag)) {
      agents.push(map.get(ag));
      map.delete(ag);
    }
  }
  for (const r of map.values()) agents.push(r);
  let updatedMs = nextSnap?.updated_ms ?? null;
  for (const r of agents) {
    if (typeof r?.fetched_at_ms === 'number' && Number.isFinite(r.fetched_at_ms)) {
      updatedMs = updatedMs == null ? r.fetched_at_ms : Math.max(updatedMs, r.fetched_at_ms);
    }
  }
  return {
    host_id: nextSnap?.host_id || hostId,
    agents,
    updated_ms: updatedMs,
  };
}

function quotaSnapDiffSig(snap) {
  if (!snap || typeof snap !== 'object') return '';
  const agents = Array.isArray(snap.agents)
    ? snap.agents.map((a) => `${a?.agent || ''}:${a?.status || ''}:${a?.cached ? 1 : 0}:${a?.fetched_at_ms || 0}`).join(',')
    : '';
  return `${snap.host_id || ''}|${snap.updated_ms || 0}|${agents}`;
}

function applyQuotaSnapshots(rawMap) {
  if (!rawMap || typeof rawMap !== 'object') return false;
  let changed = false;
  for (const [hostId, snap] of Object.entries(rawMap)) {
    const hid = String(hostId || '').trim();
    if (!hid || !snap || typeof snap !== 'object') continue;
    const hasInFlight = [...S.quotaLoading].some((k) => k.startsWith(`${hid}:`));
    if (hasInFlight) continue;
    const prev = S.quotaByHost.get(hid);
    // Keep fresher live data if client just finished a refresh after `/api/state` was sampled.
    if ((prev?.updated_ms || 0) > (snap?.updated_ms || 0)) continue;
    if (quotaSnapDiffSig(prev) !== quotaSnapDiffSig(snap)) {
      S.quotaByHost.set(hid, snap);
      changed = true;
    }
  }
  return changed;
}

/** Pure read-only cache lookup (`GET /api/quota`). Never triggers background CLI queries. */
export async function loadQuotaCache(hostId = S.quotaHost) {
  const hid = String(hostId || 'local').trim() || 'local';
  try {
    const res = await api('GET', `/api/quota?host=${enc(hid)}`);
    if (res) S.quotaByHost.set(hid, res);
    S.quotaErrByHost.delete(hid);
    return res;
  } catch (e) {
    S.quotaErrByHost.set(hid, errText(e));
    return undefined;
  } finally {
    APP.schedule();
  }
}

/** Explicit user-initiated quota query (`POST /api/quota/refresh`). Never called automatically. */
export async function refreshQuota(hostId = S.quotaHost, agent = null, { suppressHostErr = false } = {}) {
  const hid = String(hostId || 'local').trim() || 'local';
  const agKey = agent ? String(agent).trim().toLowerCase() : 'all';
  const busyKey = `${hid}:${agKey}`;
  if (S.quotaLoading.has(busyKey)) return undefined;
  S.quotaLoading.add(busyKey);
  if (!suppressHostErr) S.quotaErrByHost.delete(hid);
  APP.schedule();
  try {
    const body = agent ? { host_id: hid, agent: agKey } : { host_id: hid };
    const res = await api('POST', '/api/quota/refresh', body);
    const merged = mergeQuotaSnapshot(S.quotaByHost.get(hid), res, hid);
    S.quotaByHost.set(hid, merged);
    if (!suppressHostErr) S.quotaErrByHost.delete(hid);
    return merged;
  } catch (e) {
    if (e instanceof ApiError && e.status === 403) {
      const msg = L('当前控制台处于只读模式，无法刷新账号额度', 'Console is read-only — cannot refresh quota');
      S.quotaErrByHost.set(hid, msg);
      if (!suppressHostErr) toast(msg, 'warn');
    } else {
      const msg = errText(e);
      if (!suppressHostErr) {
        S.quotaErrByHost.set(hid, msg);
        toast(L(`查询额度失败：${msg}`, `Quota query failed: ${msg}`), 'err');
      }
    }
    return undefined;
  } finally {
    S.quotaLoading.delete(busyKey);
    APP.schedule();
  }
}

/** Query all 4 quota agents (`agy`, `codex`, `dsh`, `claude`) concurrently with progressive UI updates. */
export async function refreshAllQuota(hostId = S.quotaHost) {
  const hid = String(hostId || 'local').trim() || 'local';
  S.quotaErrByHost.delete(hid);
  const results = await Promise.allSettled(
    QUOTA_AGENT_ORDER.map((ag) => refreshQuota(hid, ag, { suppressHostErr: true })),
  );
  const anyOk = results.some((r) => r.status === 'fulfilled' && r.value);
  if (!anyOk) {
    const msg = S.quotaErrByHost.get(hid) || L('全部 Agent 额度查询失败', 'Failed to query quota across all agents');
    S.quotaErrByHost.set(hid, msg);
    toast(msg, 'err');
  }
  APP.schedule();
  return S.quotaByHost.get(hid);
}

/** Explicitly redeem a Codex rate-limit reset voucher (`POST /api/quota/reset-credit`). Never called automatically. */
export async function consumeCodexResetCredit(hostId = S.quotaHost, creditId = null) {
  const hid = String(hostId || 'local').trim() || 'local';
  const cleanCid = creditId ? String(creditId).trim() : '';
  const busyKey = `${hid}:${cleanCid || '__next__'}`;
  if (UI.quotaResetBusyKey) return undefined;
  UI.quotaResetBusyKey = busyKey;
  S.quotaErrByHost.delete(hid);
  APP.schedule();
  try {
    const body = { host_id: hid, agent: 'codex' };
    if (cleanCid) body.credit_id = cleanCid;
    const res = await api('POST', '/api/quota/reset-credit', body);
    UI.quotaResetConfirm = null;
    if (res?.report) {
      const merged = mergeQuotaSnapshot(S.quotaByHost.get(hid), {
        host_id: hid,
        agents: [res.report],
        updated_ms: res.report.fetched_at_ms || Date.now(),
      }, hid);
      S.quotaByHost.set(hid, merged);
    }
    const tone = res?.consumed ? 'ok' : (res?.outcome === 'nothingToReset' ? 'info' : 'warn');
    if (res?.message) toast(res.message, tone);
    return res;
  } catch (e) {
    toast(L(`使用重置券失败：${errText(e)}`, `Reset voucher failed: ${errText(e)}`), 'err');
    return undefined;
  } finally {
    UI.quotaResetBusyKey = '';
    APP.schedule();
  }
}

export async function loadCodexThreads(hostId = 'local', { q = '', includeArchived = false, limit = 40 } = {}) {
  const hid = String(hostId || 'local').trim() || 'local';
  S.codexThreadsState.set(hid, 'loading');
  S.codexThreadsErr.delete(hid);
  APP.schedule();
  try {
    const params = new URLSearchParams();
    params.set('host_id', hid);
    params.set('limit', String(limit));
    if (String(q || '').trim()) params.set('q', String(q).trim());
    if (includeArchived) params.set('include_archived', '1');
    const res = await api('GET', `/api/codex/threads?${params.toString()}`);
    S.codexThreadsByHost.set(hid, Array.isArray(res?.threads) ? res.threads : []);
    S.codexThreadsState.set(hid, 'ok');
    APP.schedule();
    return res;
  } catch (e) {
    S.codexThreadsState.set(hid, 'err');
    S.codexThreadsErr.set(hid, errText(e));
    APP.schedule();
    return undefined;
  }
}

export async function resumeCodexThreadApi(payload) {
  const tid = String(payload?.thread_id || '').trim();
  if (!tid) return undefined;
  const busyKey = `resume-cx:${tid}`;
  if (UI.busy.has(busyKey)) return undefined;
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const res = await api('POST', '/api/codex/threads/resume', payload);
    UI.modal = null;
    await loadAll();
    if (res?.session_id) APP.openSession(res.session_id);
    if (res?.already_live) {
      toast(L('该 Codex 线程已在线，已为你跳转打开', 'Codex thread is already live; switched to it'), 'info');
    } else if (res?.woken) {
      toast(L('已唤醒休眠中的 Codex 线程', 'Woke suspended Codex thread'), 'ok');
    } else {
      const tgt = res?.tmux_target || res?.pane_id || '';
      toast(L(`已在 tmux 恢复 Codex 线程 ${tgt}`, `Resumed Codex thread in tmux ${tgt}`), 'ok');
    }
    return res;
  } catch (e) {
    toast(L(`恢复 Codex 线程失败：${errText(e)}`, `Failed to resume Codex thread: ${errText(e)}`), 'err');
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

const CODEX_DOCTOR_TTL_MS = 60_000;

export function isCodexDoctorFresh(hostId = 'local', now = Date.now()) {
  const hid = String(hostId || 'local').trim() || 'local';
  if (!S.codexDoctorByHost.has(hid)) return false;
  const ts = S.codexDoctorFetchedAt.get(hid) || 0;
  return ts > 0 && (now - ts) < CODEX_DOCTOR_TTL_MS;
}

export async function loadCodexDoctor(hostId = 'local', { force = false } = {}) {
  const hid = String(hostId || 'local').trim() || 'local';
  if (S.codexDoctorLoading.has(hid)) {
    return S.codexDoctorByHost.get(hid);
  }
  if (!force && isCodexDoctorFresh(hid)) {
    return S.codexDoctorByHost.get(hid);
  }
  S.codexDoctorLoading.add(hid);
  APP.schedule();
  try {
    const res = await api('GET', `/api/doctor/codex?host_id=${enc(hid)}`);
    S.codexDoctorByHost.set(hid, res);
    S.codexDoctorFetchedAt.set(hid, Date.now());
    return res;
  } catch (e) {
    S.codexDoctorByHost.set(hid, { host_id: hid, ok: false, warnings: 0, errors: 1, error: errText(e), findings: [], fix_cmd: 'starfane install --agent codex' });
    S.codexDoctorFetchedAt.set(hid, Date.now());
    return undefined;
  } finally {
    S.codexDoctorLoading.delete(hid);
    APP.schedule();
  }
}

export async function suspendSessionApi(sessionId, { allowFresh = false } = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) return undefined;
  const busyKey = `suspend:${sid}`;
  if (UI.busy.has(busyKey)) return undefined;
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const r = await api('POST', `/api/sessions/${enc(sid)}/suspend`, { allow_fresh: Boolean(allowFresh) });
    if (r?.session) upsertSession(r.session);
    if (S.sync?.available) loadSyncOverview({ silent: true });
    if (UI.modal === 'suspend-fresh' && UI.suspendFreshSessionId === sid) {
      APP.closeModal();
    }
    toast(
      r?.resume_mode === 'fresh'
        ? L('会话进程已休眠释放，终端窗口已保留（唤醒将重开空白会话）', 'Session suspended to save resources; terminal kept open (wake will start a fresh session)')
        : L('会话进程已休眠释放，终端窗口已保留（唤醒将恢复原会话）', 'Session suspended to save resources; terminal kept open (wake will restore original session)'),
      'ok',
    );
    return r;
  } catch (e) {
    if (!allowFresh && e instanceof ApiError && e.status === 400 && /no_resumable_id|no resumable conversation id/i.test(e.message || '')) {
      UI.suspendFreshSessionId = sid;
      UI.modal = 'suspend-fresh';
      APP.rerender();
      return undefined;
    }
    if (e instanceof ApiError && e.status === 403) {
      toast(L('当前控制台处于只读模式，无法休眠会话', 'Console is read-only — cannot suspend sessions'), 'warn');
    } else {
      toast(L(`休眠会话失败：${errText(e)}`, `Failed to suspend session: ${errText(e)}`), 'err');
    }
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function dismissDiskAlertApi(alertId) {
  const id = String(alertId || '').trim();
  if (!id) return undefined;
  const busyKey = `disk-dismiss:${id}`;
  if (UI.busy.has(busyKey)) return undefined;
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const r = await api('POST', `/api/disk-alerts/${enc(id)}/dismiss`, {});
    S.diskAlerts = (S.diskAlerts || []).filter((a) => a.id !== id);
    toast(L('已暂忽略该磁盘写放大告警 15 分钟', 'Disk-burn alert snoozed for 15 minutes'), 'ok');
    return r;
  } catch (e) {
    toast(L(`忽略告警失败：${errText(e)}`, `Failed to dismiss alert: ${errText(e)}`), 'err');
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function compactAgyDbApi(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return undefined;
  const s = S.sessions.get(sid);
  if (s && s.state === 'working') {
    if (!S.autoCompactAgyOnIdle) S.autoCompactAgyOnIdle = new Set();
    if (S.autoCompactAgyOnIdle.has(sid)) {
      S.autoCompactAgyOnIdle.delete(sid);
      toast(L('已取消空闲后自动压缩', 'Cancelled auto-compact on idle'), 'ok');
      APP.patchTelemetryStrip(sid);
      APP.rerender();
      return { scheduled: false };
    }
    S.autoCompactAgyOnIdle.add(sid);
    toast(
      L('已预约：本轮对话结束进入空闲后将自动压缩释放数据库与进程内存', 'Scheduled: DB and process memory will auto-compact when this turn becomes idle'),
      'ok',
    );
    APP.patchTelemetryStrip(sid);
    APP.rerender();
    return { scheduled: true };
  }
  if (s && s.state === 'starting') {
    toast(L('会话正在启动，请稍候进入空闲后再压缩数据库', 'Session is starting — wait until idle before compacting DB'), 'warn');
    return undefined;
  }
  const busyKey = `compact-db:${sid}`;
  if (UI.busy.has(busyKey)) return undefined;
  UI.busy.add(busyKey);
  toast(L('正在短暂休眠并压缩 AGY 数据库，完成后自动恢复会话…', 'Briefly suspending and compacting AGY DB; will auto-resume session…'), 'info');
  APP.schedule();
  try {
    const r = await api('POST', `/api/sessions/${enc(sid)}/compact-db`, {});
    invalidateTranscriptEtag(sid);
    if (r?.session) {
      upsertSession(r.session);
    }
    if (typeof r?.after_bytes === 'number' && r.after_bytes > 0) {
      S.agyDbSizes.set(sid, r.after_bytes);
      APP.patchTelemetryStrip(sid);
    }
    const before = Number(r?.before_bytes) || 0;
    const after = Number(r?.after_bytes) || 0;
    const savedBytes = Math.max(0, before - after);
    const fmtMb = (b) => `${((Number(b) || 0) / (1024 * 1024)).toFixed(1)} MB`;
    const resumedNote = r?.resumed ? L('（已原位自动恢复）', ' (resumed in-place)') : '';
    toast(
      L(
        `AGY 数据库已压缩：${fmtMb(before)} → ${fmtMb(after)}，释放 ${fmtMb(savedBytes)}${resumedNote}`,
        `AGY DB compacted: ${fmtMb(before)} → ${fmtMb(after)}, saved ${fmtMb(savedBytes)}${resumedNote}`,
      ),
      'ok',
    );
    return r;
  } catch (e) {
    toast(L(`压缩 AGY 数据库失败：${errText(e)}`, `Failed to compact AGY DB: ${errText(e)}`), 'err');
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function resumeSessionApi(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return undefined;
  const busyKey = `resume:${sid}`;
  if (UI.busy.has(busyKey)) return undefined;
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const r = await api('POST', `/api/sessions/${enc(sid)}/resume`, {});
    if (r?.session) {
      upsertSession(r.session);
      loadSessionOutput(r.session, { silent: true, force: true });
    }
    if (S.sync?.available) loadSyncOverview({ silent: true });
    toast(L('已唤醒原会话，正在恢复对话上下文…', 'Session woken — restoring original conversation…'), 'ok');
    return r;
  } catch (e) {
    if (e instanceof ApiError && e.status === 403) {
      toast(L('当前控制台处于只读模式，无法唤醒会话', 'Console is read-only — cannot wake session'), 'warn');
    } else {
      toast(L(`唤醒会话失败：${errText(e)}`, `Failed to wake session: ${errText(e)}`), 'err');
    }
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function renameHostApi(hostId, displayName) {
  return act(`rename-host:${hostId}`, async () => {
    const rec = await api('POST', `/api/hosts/${enc(hostId)}/rename`, { display_name: displayName });
    if (rec?.id) S.hosts.set(rec.id, rec);
    for (const [sid, s] of S.sessions.entries()) {
      if ((s.host_id || 'local') === hostId) {
        S.sessions.set(sid, { ...s, host_display_name: rec.display_name || displayName });
      }
    }
    bumpSessionsRev();
    APP.closeModal();
    APP.schedule();
    return rec;
  }, (r) => L(`主机名称已更新为「${r?.display_name || displayName}」`, `Host renamed to "${r?.display_name || displayName}"`));
}

export async function loadHostConfigsApi({ silent = false } = {}) {
  S.hostConfigsState = 'loading';
  try {
    const list = await api('GET', '/api/hosts/configs');
    S.hostConfigs = Array.isArray(list) ? list : [];
    S.hostConfigsState = 'ok';
    APP.schedule();
    return S.hostConfigs;
  } catch (e) {
    S.hostConfigsState = 'err';
    if (!silent) toast(L(`加载主机配置失败：${errText(e)}`, `Failed to load host configs: ${errText(e)}`), 'err');
    APP.schedule();
    return [];
  }
}

export async function loadSshCandidatesApi({ silent = false } = {}) {
  S.sshCandidatesState = 'loading';
  S.sshCandidatesErr = '';
  APP.schedule();
  try {
    const list = await api('GET', '/api/hosts/ssh-candidates');
    S.sshCandidates = Array.isArray(list) ? list : [];
    S.sshCandidatesState = 'ok';
    APP.schedule();
    return S.sshCandidates;
  } catch (e) {
    S.sshCandidatesState = 'err';
    S.sshCandidatesErr = errText(e);
    if (!silent) toast(L(`读取 ~/.ssh/config 失败：${errText(e)}`, `Failed to read ~/.ssh/config: ${errText(e)}`), 'err');
    APP.schedule();
    return [];
  }
}

export async function preflightHostApi(payload) {
  const mm = UI.machineModal;
  mm.preflightBusy = true;
  mm.err = '';
  mm.preflight = null;
  APP.schedule();
  try {
    const rep = await api('POST', '/api/hosts/preflight', payload);
    mm.preflight = rep || null;
    APP.schedule();
    return rep;
  } catch (e) {
    mm.err = errText(e);
    APP.schedule();
    return null;
  } finally {
    mm.preflightBusy = false;
    APP.schedule();
  }
}

export async function addHostApi(payload, { closeOnSuccess = true } = {}) {
  const mm = UI.machineModal;
  mm.err = '';
  const busyKey = 'machine:save';
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const res = await api('POST', '/api/hosts', payload);
    if (res?.host?.id) S.hosts.set(res.host.id, res.host);
    await Promise.all([
      syncStateSilent({ refreshActive: false }),
      loadHostConfigsApi({ silent: true }),
      loadSshCandidatesApi({ silent: true }),
    ]);
    toast(L(`已添加机器「${res?.host?.display_name || payload.display_name || payload.id}」并开始连接`, `Added machine "${res?.host?.display_name || payload.display_name || payload.id}"`), 'ok');
    if (closeOnSuccess) APP.closeModal();
    APP.schedule();
    return res;
  } catch (e) {
    mm.err = errText(e);
    toast(L(`添加机器失败：${errText(e)}`, `Failed to add machine: ${errText(e)}`), 'err');
    APP.schedule();
    return null;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function batchAddSshCandidatesApi(candidates) {
  const list = Array.isArray(candidates) ? candidates : [];
  if (!list.length) return { ok: 0, failed: [] };
  const mm = UI.machineModal;
  mm.batchBusy = true;
  mm.batchMsg = '';
  mm.err = '';
  APP.schedule();
  let ok = 0;
  const failed = [];
  try {
    for (const c of list) {
      try {
        const res = await api('POST', '/api/hosts', {
          id: c.suggested_id,
          display_name: c.suggested_display_name || c.alias,
          kind: 'ssh',
          enabled: true,
          ssh_target: c.alias,
        });
        if (res?.host?.id) S.hosts.set(res.host.id, res.host);
        mm.sshSelected.delete(c.alias);
        ok += 1;
      } catch (e) {
        failed.push(`${c.alias}: ${errText(e)}`);
      }
    }
    await Promise.all([
      syncStateSilent({ refreshActive: false }),
      loadHostConfigsApi({ silent: true }),
      loadSshCandidatesApi({ silent: true }),
    ]);
    if (ok > 0 && failed.length === 0) {
      toast(L(`已批量导入 ${ok} 台 SSH 机器`, `Imported ${ok} SSH machine(s)`), 'ok');
      APP.closeModal();
    } else if (ok > 0) {
      mm.batchMsg = L(`已导入 ${ok} 台，${failed.length} 台失败：${failed.join('；')}`, `Imported ${ok}, ${failed.length} failed: ${failed.join('; ')}`);
      toast(mm.batchMsg, 'warn');
    } else {
      mm.err = failed.join('；') || L('批量导入失败', 'Batch import failed');
      toast(mm.err, 'err');
    }
    APP.schedule();
    return { ok, failed };
  } finally {
    mm.batchBusy = false;
    APP.schedule();
  }
}

export async function updateHostApi(hostId, payload) {
  const mm = UI.machineModal;
  mm.err = '';
  const busyKey = 'machine:save';
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const res = await api('PATCH', `/api/hosts/${enc(hostId)}`, payload);
    if (res?.host?.id) S.hosts.set(res.host.id, res.host);
    else if (payload.enabled === false) S.hosts.delete(hostId);
    await Promise.all([
      syncStateSilent({ refreshActive: false }),
      loadHostConfigsApi({ silent: true }),
    ]);
    toast(L(`机器「${res?.host?.display_name || hostId}」配置已热生效`, `Machine "${res?.host?.display_name || hostId}" updated`), 'ok');
    APP.closeModal();
    APP.schedule();
    return res;
  } catch (e) {
    mm.err = errText(e);
    toast(L(`保存机器配置失败：${errText(e)}`, `Failed to update machine: ${errText(e)}`), 'err');
    APP.schedule();
    return null;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function deleteHostApi(hostId) {
  const mm = UI.machineModal;
  mm.err = '';
  const busyKey = `machine:del:${hostId}`;
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const res = await api('DELETE', `/api/hosts/${enc(hostId)}`);
    S.hosts.delete(hostId);
    await Promise.all([
      syncStateSilent({ refreshActive: true }),
      loadHostConfigsApi({ silent: true }),
      loadSshCandidatesApi({ silent: true }),
    ]);
    pickDefaultSession();
    toast(L(`已移除机器「${hostId}」配置`, `Removed machine "${hostId}"`), 'ok');
    APP.closeModal();
    APP.schedule();
    return res;
  } catch (e) {
    mm.err = errText(e);
    toast(L(`移除机器失败：${errText(e)}`, `Failed to remove machine: ${errText(e)}`), 'err');
    APP.schedule();
    return null;
  } finally {
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function batchSessionsApi(action, sessionIds) {
  const ids = [...new Set((Array.isArray(sessionIds) ? sessionIds : []).map((x) => String(x || '').trim()).filter(Boolean))];
  if (!ids.length) return { action, ok_ids: [], skipped_ids: [], failed: [] };
  return act(`batch:${action}`, async () => {
    const res = await api('POST', '/api/sessions/batch', { action, session_ids: ids });
    if (action === 'close_suspended') UI.cleanupConfirmClose = false;
    await syncStateSilent({ refreshActive: true });
    pickDefaultSession();
    APP.schedule();
    return res;
  }, (r) => {
    const okCount = Array.isArray(r?.ok_ids) ? r.ok_ids.length : 0;
    const failCount = Array.isArray(r?.failed) ? r.failed.length : 0;
    if (okCount === 0 && failCount === 0) {
      return L('没有符合条件的会话需要处理', 'No eligible sessions needed action');
    }
    const verb = action === 'suspend_idle'
      ? L('休眠', 'Suspended')
      : L('关闭已休眠占位', 'Closed suspended');
    if (failCount > 0) {
      return L(`已${verb} ${okCount} 个会话（${failCount} 个未完成）`, `${verb} ${okCount} session(s) (${failCount} failed)`);
    }
    return L(`已${verb} ${okCount} 个会话`, `${verb} ${okCount} session(s)`);
  });
}

export async function updateDiscoveryPolicyApi(patch = {}) {
  return act('discovery:policy', async () => {
    const res = await api('POST', '/api/discovery/policy', patch);
    if (res && typeof res === 'object') {
      S.discoveryPolicy = normalizeDiscoveryPolicy(res);
      UI.cleanupPolicyIdleMins = null;
      UI.cleanupPolicyArchiveHours = null;
      UI.cleanupPolicyCap = null;
    }
    await syncStateSilent();
    APP.schedule();
    return res;
  }, () => L('已更新自动休眠与归档策略', 'Updated auto-suspend & archive policy'));
}

function keySentToastLabel(key, keys = [], text = null) {
  if (text) return L('已提交自定义回答', 'Submitted custom answer');
  if (Array.isArray(keys) && keys.length > 1) {
    const last = keys[keys.length - 1];
    if (last === 'Space') return L('已切换选项勾选状态', 'Toggled option selection');
    if (last === 'Enter') return L('已选中并提交选项', 'Selected and submitted option');
  }
  return {
    Up: L('已发送 ↑ 上移按键', 'Sent ↑ Up key'),
    Down: L('已发送 ↓ 下移按键', 'Sent ↓ Down key'),
    Left: L('已发送 ← 上一题', 'Sent ← Previous'),
    Right: L('已发送 → 下一题', 'Sent → Next'),
    Tab: L('已发送 Tab 切换', 'Sent Tab key'),
    Space: L('已发送 Space 勾选', 'Sent Space toggle'),
    Backspace: L('已发送 Backspace 退格', 'Sent Backspace key'),
    Enter: L('已发送 ↵ 确认 (Enter)', 'Sent ↵ Confirm (Enter)'),
    Escape: L('已发送 Esc 取消', 'Sent Esc Cancel'),
  }[key] || L(`已发送按键 ${key}`, `Sent key ${key}`);
}

export async function sendSessionKeysApi(sessionId, { keys = [], text = null, submitText = true, busyTag = '', toastLabel = '' } = {}) {
  const sid = String(sessionId || '').trim();
  const cleanKeys = (Array.isArray(keys) ? keys : []).map((x) => String(x || '').trim()).filter(Boolean);
  const cleanText = typeof text === 'string' && text.length ? text : null;
  if (!sid || (!cleanKeys.length && !cleanText)) return undefined;
  const busyKey = `key:${sid}`;
  const btnBusyKey = busyTag ? `key:${sid}:${busyTag}` : (cleanKeys.length === 1 && !cleanText ? `key:${sid}:${cleanKeys[0]}` : '');
  if (UI.busy.has(busyKey)) return undefined;
  const initialPane = S.sessions.get(sid)?.pane || null;
  const isInterrupt = cleanKeys.some((k) => k === 'Escape' || k === 'C-c');
  UI.busy.add(busyKey);
  if (btnBusyKey) UI.busy.add(btnBusyKey);
  APP.schedule();
  try {
    const payload = cleanKeys.length === 1 && !cleanText
      ? { key: cleanKeys[0] }
      : {
        keys: cleanKeys,
        ...(cleanText ? { text: cleanText, submit_text: submitText !== false } : {}),
      };
    const res = await api('POST', `/api/sessions/${enc(sid)}/key`, payload);
    toast(toastLabel || keySentToastLabel(cleanKeys[0] || '', cleanKeys, cleanText), 'ok');
    let reloadedCk = false;
    const refreshAfterKey = async () => {
      await syncStateSilent();
      const latest = S.sessions.get(sid);
      if (latest && latest.state !== 'ended') {
        loadSessionOutput(latest, { silent: true, forcePreview: true, force: true });
      } else if (initialPane) {
        loadPreview(initialPane, { mode: pvModeOf(initialPane), silent: true, force: true });
      }
      if (isInterrupt && !reloadedCk && UI.modal === 'rewind' && UI.rewindSessionId === sid && latest && latest.state !== 'working') {
        reloadedCk = true;
        loadCheckpoints(sid);
      }
    };
    setTimeout(refreshAfterKey, 140);
    setTimeout(refreshAfterKey, 550);
    if (isInterrupt) {
      setTimeout(async () => {
        await refreshAfterKey();
        if (S.sessions.get(sid)?.state === 'working') {
          setTimeout(() => {
            if (S.sessions.get(sid)?.state === 'working') refreshAfterKey();
          }, 1150);
        }
      }, 1450);
    }
    return res;
  } catch (e) {
    if (e instanceof ApiError && e.status === 403) {
      toast(
        L('当前控制台处于只读模式，无法向终端发送交互按键', 'Console is read-only — cannot send interactive keys to terminal'),
        'warn',
      );
    } else {
      toast(
        L(`发送按键失败：${errText(e)}`, `Failed to send key: ${errText(e)}`),
        'err',
      );
    }
    return undefined;
  } finally {
    UI.busy.delete(busyKey);
    if (btnBusyKey) UI.busy.delete(btnBusyKey);
    APP.schedule();
  }
}

export async function sendSessionKeyApi(sessionId, key) {
  const k = String(key || '').trim();
  if (!k) return undefined;
  const sid = String(sessionId || '').trim();
  const wasWorking = sid ? S.sessions.get(sid)?.state === 'working' : false;
  const toastLabel = k === 'Escape' && wasWorking
    ? L('已发送 Esc 中断，等待会话停止…', 'Sent Esc interrupt, waiting for idle…')
    : keySentToastLabel(k);
  return sendSessionKeysApi(sid, { keys: [k], busyTag: k, toastLabel });
}

export async function closeSessionApi(sessionId, { isSplitPane = false } = {}) {
  const initial = sessionId ? S.sessions.get(sessionId) : null;
  const label = initial?.tmux_label || initial?.tmux_target || initial?.pane || sessionId || '';
  return act(`close-session:${sessionId}`, async () => {
    const res = await api('POST', `/api/sessions/${enc(sessionId)}/close`, {});
    const cur = S.sessions.get(sessionId);
    const selObj = UI.selSession ? S.sessions.get(UI.selSession) : null;
    const selIsClosed = UI.selSession === sessionId
      || Boolean(selObj?.is_subagent && selObj.parent_session_id === sessionId);
    const argObj = UI.arg ? S.sessions.get(UI.arg) : null;
    const argIsClosed = UI.arg === sessionId
      || Boolean(argObj?.is_subagent && argObj.parent_session_id === sessionId);

    if (cur) {
      const ended = { ...cur, state: 'ended', last_error: null };
      if (!UI.showEnded || ended.discovered_only) {
        S.sessions.delete(sessionId);
      } else {
        S.sessions.set(sessionId, ended);
      }
      if (!UI.showEnded) {
        for (const [subId, sub] of S.sessions.entries()) {
          if (sub.is_subagent && sub.parent_session_id === sessionId) {
            S.sessions.delete(subId);
          }
        }
      }
      bumpSessionsRev();
    }
    if (S.attention.length) {
      S.attention = S.attention.filter((a) => a.session_id !== sessionId);
    }
    if (S.sync?.available) {
      S.sync = { ...S.sync, syncs: (S.sync.syncs || []).filter((x) => x.session_id !== sessionId) };
      loadSyncOverview({ silent: true });
    }
    if (UI.drawer?.kind === 'session' && UI.drawer.sessionId === sessionId) {
      APP.closeDrawer();
    } else if (UI.drawer?.kind === 'terminal' && cur?.pane && UI.drawer.pane === cur.pane) {
      APP.closeDrawer();
    }
    if (selIsClosed && (!UI.showEnded || !S.sessions.has(UI.selSession))) {
      UI.selSession = null;
    }
    pickDefaultSession();
    if (UI.focusMode && !currentSession()) {
      APP.setFocusMode(false, { silent: true });
    } else if (argIsClosed && (!UI.showEnded || !S.sessions.has(UI.arg))) {
      UI.arg = UI.selSession || null;
      if (UI.view === 'workspace') history.replaceState(null, '', workspaceHash(UI.arg || '', UI.focusMode));
    }
    APP.closeModal();
    APP.schedule();
    return res;
  }, (r) => {
    const disp = label || r?.tmux_target || r?.pane || '';
    const suffix = disp ? ` ${disp}` : '';
    return isSplitPane
      ? L(`已关闭窗格${suffix}`, `Closed pane${suffix}`)
      : L(`已关闭窗口${suffix}`, `Closed window${suffix}`);
  });
}

function isUnreadAttentionKind(kind) {
  return kind === 'turn_unread' || kind === 'feishu_unread';
}

/** Best-effort silent POST reporting foreground Web view presence or turn read-receipt. */
export async function markSessionSeenApi(sessionId, { seenStateSinceMs = null, watching = true, silent = true } = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  const seenMs = seenStateSinceMs != null ? Number(seenStateSinceMs) : 0;
  const body = {
    watching: Boolean(watching),
    ...(Number.isFinite(seenMs) && seenMs > 0 ? { seen_state_since_ms: seenMs } : {}),
  };
  try {
    const res = await api('POST', `/api/sessions/${encodeURIComponent(sid)}/seen`, body);
    if (Number.isFinite(seenMs) && seenMs > 0 && S.attention.length) {
      const next = S.attention.filter((a) => !(isUnreadAttentionKind(a.kind) && a.session_id === sid));
      if (next.length !== S.attention.length) {
        S.attention = next;
        APP.schedule();
      }
    }
    return res;
  } catch (e) {
    if (!silent) throw e;
    return null;
  }
}

/** Dismiss all unread turn / Feishu notices from the Web Inbox without touching blockers or approvals. */
export async function dismissAllFeishuUnreadApi() {
  const res = await api('POST', '/api/attention/feishu-unread/dismiss-all', {});
  if (S.attention.length) {
    const next = S.attention.filter((a) => !isUnreadAttentionKind(a.kind));
    if (next.length !== S.attention.length) {
      S.attention = next;
      APP.schedule();
    }
  }
  return res;
}

export async function loadHandoffs(sessionId) {
  if (!sessionId) return;
  S.handoffs.set(sessionId, { state: 'loading', items: [] });
  APP.schedule();
  try {
    const items = await api('GET', `/api/handoffs${qs({ session: sessionId })}`);
    S.handoffs.set(sessionId, { state: 'ok', items: items || [] });
  } catch (e) {
    S.handoffs.set(sessionId, { state: 'err', err: errText(e), items: [] });
  }
  APP.schedule();
}

export async function loadReviews() {
  if (S.reviewsState === 'loading') return;
  S.reviewsState = 'loading';
  APP.schedule();
  try {
    const list = await api('GET', '/api/reviews');
    S.reviews = new Map((list || []).map((r) => [r.id, r]));
    S.reviewsState = 'ok';
    S.reviewsErr = null;
  } catch (e) {
    S.reviewsState = 'err';
    S.reviewsErr = errText(e);
  }
  APP.schedule();
}

export async function refreshReview(id) {
  try {
    const r = await api('GET', `/api/reviews/${enc(id)}`);
    if (r && r.id) S.reviews.set(r.id, r);
  } catch (e) { console.warn('review refresh failed', id, e); }
  APP.schedule();
}

export function ensureReview(id) {
  if (!id || S.reviews.has(id) || UI.busy.has(`rv:${id}`)) return S.reviews.get(id);
  UI.busy.add(`rv:${id}`);
  refreshReview(id).finally(() => UI.busy.delete(`rv:${id}`));
  return undefined;
}

export async function loadPrecision() {
  S.precisionState = 'loading';
  APP.schedule();
  try {
    S.precision = await api('GET', `/api/reviews/precision${qs({ agent: UI.precAgent })}`) || [];
    S.precisionState = 'ok';
    S.precisionErr = null;
  } catch (e) {
    S.precisionState = 'err';
    S.precisionErr = errText(e);
  }
  APP.schedule();
}

export function artifact(id) {
  let a = S.artifacts.get(id);
  if (!a) {
    a = { state: 'loading' };
    S.artifacts.set(id, a);
    api('GET', `/api/artifacts/${enc(id)}`)
      .then((d) => { a.state = 'ok'; a.data = d; })
      .catch((e) => { a.state = 'err'; a.err = errText(e); })
      .finally(APP.schedule);
  }
  return a;
}

function handleOutputEvent(d) {
  const sid = d?.session_id;
  if (!sid || typeof sid !== 'string') return false;
  const pendingFb = sessionOutputFallbackTimers.get(sid);
  if (pendingFb) {
    clearTimeout(pendingFb);
    sessionOutputFallbackTimers.delete(sid);
  }
  const now = Date.now();
  let s = S.sessions.get(sid) || null;
  let metricsChanged = false;
  if (d.metrics && typeof d.metrics === 'object' && s) {
    if (JSON.stringify(s.metrics || null) !== JSON.stringify(d.metrics)) {
      s = { ...s, metrics: d.metrics };
      S.sessions.set(sid, s);
      bumpSessionsRev();
      APP.patchTelemetryStrip(sid);
      metricsChanged = true;
    }
  }
  const isActive = sid === currentSession()?.session_id;
  const hasLiveTail = typeof d.live_tail === 'string';
  if (hasLiveTail) {
    setLiveTailEntry(sid, d.live_tail, now);
  }

  const cur = S.transcripts.get(sid);
  const appended = Array.isArray(d.appended_messages) ? d.appended_messages : [];
  const hasAppended = appended.length > 0 && typeof d.start_seq === 'number' && Number.isFinite(d.start_seq);
  let handledInline = false;
  let needsReload = false;

  if (cur?.state === 'ok' && hasAppended) {
    if (cur.source === 'none' && d.start_seq > 0) {
      needsReload = true;
    } else {
      const curStart = Number.isFinite(cur.startSeq) ? cur.startSeq : 0;
      const curLen = Array.isArray(cur.messages) ? cur.messages.length : 0;
      const curTotal = Number.isFinite(cur.totalMessages) ? cur.totalMessages : (curStart + curLen);
      const curEnd = curStart + curLen;
      const isContiguous = d.start_seq === curTotal && !cur.autoPollPaused && curEnd === curTotal;
      const isOverlap = !isContiguous && !cur.autoPollPaused && d.start_seq >= curStart && d.start_seq < curEnd;
      if (isContiguous || isOverlap) {
        const prefixLen = isContiguous ? curLen : (d.start_seq - curStart);
        const hasAuthoritativeTotal = typeof d.total_messages === 'number' && Number.isFinite(d.total_messages);
        const isAuthoritativeTail = isOverlap && hasAuthoritativeTotal && (d.start_seq + appended.length === d.total_messages);
        let nextMsgs = [...cur.messages.slice(0, prefixLen), ...appended];
        if (isOverlap && !isAuthoritativeTail && prefixLen + appended.length < curLen) {
          nextMsgs = [...nextMsgs, ...cur.messages.slice(prefixLen + appended.length)];
        }
        let nextStartSeq = curStart;
        if (!cur.explicitAll) {
          const cap = Math.max(COMPACT_TRANSCRIPT_THRESHOLD, UI.trLimit.get(sid) || TRANSCRIPT_LIMIT);
          if (nextMsgs.length > cap) {
            let drop = nextMsgs.length - cap;
            // Keep at least the latest real user prompt inside the live window during long CoT/tool turns.
            let lastUserPos = -1;
            for (let k = nextMsgs.length - 1; k >= 0; k--) {
              if (nextMsgs[k]?.role === 'user' && !isSystemWakePrompt(nextMsgs[k])) {
                lastUserPos = k;
                break;
              }
            }
            if (lastUserPos >= 0 && lastUserPos < drop && (nextMsgs.length - lastUserPos) <= 260) {
              drop = lastUserPos;
            }
            if (drop > 0) {
              nextMsgs = nextMsgs.slice(drop);
              nextStartSeq += drop;
            }
          }
        }
        let nextUserPrompts = cur.userPrompts || null;
        if (Array.isArray(nextUserPrompts) && Array.isArray(d.appended_messages) && Number.isFinite(d.start_seq)) {
          let basePrompts = nextUserPrompts.filter((p) => p.seq < d.start_seq);
          let changedPrompts = basePrompts.length !== nextUserPrompts.length;
          let nextIdx = basePrompts.length ? basePrompts[basePrompts.length - 1].idx : 0;
          for (let k = 0; k < d.appended_messages.length; k++) {
            const m = d.appended_messages[k];
            if (m?.role === 'user' && !isSystemWakePrompt(m)) {
              nextIdx++;
              basePrompts = [...basePrompts, {
                idx: nextIdx,
                seq: d.start_seq + k,
                text: String(m.text || '').replace(/\s+/g, ' ').trim().slice(0, 240),
                ts_ms: m.ts_ms || null,
              }];
              changedPrompts = true;
            }
          }
          if (changedPrompts) nextUserPrompts = basePrompts;
        }
        const nextHasMore = nextStartSeq > 0;
        const nextTotal = isAuthoritativeTail
          ? d.total_messages
          : (hasAuthoritativeTotal
            ? Math.max(d.total_messages, nextStartSeq + nextMsgs.length)
            : Math.max(curTotal, nextStartSeq + nextMsgs.length));
        const nextHash = hashTranscriptPayload('transcript', nextStartSeq, nextTotal, nextHasMore, nextMsgs);
        const nextEntry = {
          ...cur,
          state: 'ok',
          source: 'transcript',
          messages: nextMsgs,
          userPrompts: nextUserPrompts,
          hasMore: nextHasMore,
          totalMessages: nextTotal,
          startSeq: nextStartSeq,
          nextBefore: nextHasMore ? nextStartSeq : null,
          loadedAll: !nextHasMore,
          autoPollPaused: false,
          latestTotalMessages: null,
          limit: Math.max(cur.limit || TRANSCRIPT_LIMIT, nextMsgs.length),
          hash: nextHash,
          live_tail: hasLiveTail ? d.live_tail : cur.live_tail,
          liveTailUpdatedMs: hasLiveTail ? now : (cur.liveTailUpdatedMs || 0),
          err: null,
          staleErr: null,
          updatedMs: now,
        };
        setTranscriptEntry(sid, nextEntry);
        reconcileOptimisticTurns(sid, nextEntry);
        handledInline = true;
        if (isActive) APP.notifyOutputUpdated(sid);
      } else if (cur.autoPollPaused && typeof d.total_messages === 'number' && Number.isFinite(d.total_messages)) {
        setTranscriptEntry(sid, {
          ...cur,
          latestTotalMessages: Math.max(cur.latestTotalMessages || 0, d.total_messages),
          live_tail: hasLiveTail ? d.live_tail : cur.live_tail,
          liveTailUpdatedMs: hasLiveTail ? now : (cur.liveTailUpdatedMs || 0),
          staleErr: null,
          updatedMs: now,
        });
        handledInline = true;
        if (isActive) APP.notifyOutputUpdated(sid);
      } else if (isActive) {
        needsReload = true;
      }
    }
  } else if (hasLiveTail && cur?.state === 'ok') {
    cur.live_tail = d.live_tail;
    cur.liveTailUpdatedMs = now;
    cur.staleErr = null;
    if (isActive && s && s.agent !== 'shell' && UI.outputMode === 'reading') {
      APP.notifyOutputUpdated(sid);
    }
  } else if (hasLiveTail && isActive && s && s.agent !== 'shell' && UI.outputMode === 'reading') {
    APP.notifyOutputUpdated(sid);
  }

  if (isActive && s && s.state !== 'ended' && !document.hidden) {
    const isRawMode = s.agent === 'shell' || UI.outputMode === 'raw';
    if (isRawMode) {
      if ((d.dirty || hasLiveTail) && s.pane) {
        const pvMode = pvModeOf(s.pane);
        const existingPv = S.previews.get(pvKeyOf(s.pane, pvMode));
        if (pvMode !== 'all' && !existingPv?.paginated) {
          loadPreview(s.pane, { mode: pvMode, silent: true });
        }
      }
    } else {
      const latestTr = S.transcripts.get(sid);
      const needsTranscriptRefresh = !handledInline && (d.dirty || needsReload || (hasAppended && (!cur || cur.state !== 'ok')));
      if (needsTranscriptRefresh) {
        loadSessionOutput(s, { silent: true });
      } else if (hasLiveTail && s.pane && (!latestTr || latestTr.state !== 'ok' || latestTr.source === 'none' || latestTr.unsupported)) {
        const pvMode = pvModeOf(s.pane);
        const existingPv = S.previews.get(pvKeyOf(s.pane, pvMode));
        if (pvMode !== 'all' && !existingPv?.paginated) {
          loadPreview(s.pane, { mode: pvMode, silent: true });
        }
      }
    }
  }
  return metricsChanged;
}

function handleEvent(type, d) {
  if (d?.seq) S.lastSeq = Math.max(S.lastSeq, d.seq);
  switch (type) {
    case 'ping':
      if (d?.hello) {
        if (setLang(d.lang)) {
          S.slashCmds.clear();
          APP.rerender();
        }
        if (d.version) S.version = d.version;
        const prevUptimeMs = S.uptimeMs;
        if (typeof d.uptime_ms === 'number') S.uptimeMs = d.uptime_ms;
        if (checkUiHash(d.ui_hash)) return;
        const restarted = prevUptimeMs != null && typeof d.uptime_ms === 'number' && d.uptime_ms < prevUptimeMs;
        if (document.hidden) {
          if (restarted || !S.loaded) pendingFullReloadOnVisible = true;
        } else if ((restarted || !S.loaded || (Date.now() - S.lastLoad > 1500)) && !loadAllInFlight) {
          loadAll();
        }
      }
      return;
    case 'restarting': {
      S.restarting = true;
      S.conn = 'connecting';
      S.healthFails = 0;
      S.retry = 0;
      clearTimeout(S.reconnectTimer);
      if (isSseLeader()) {
        if (S.es) {
          S.es.close();
          S.es = null;
        }
        broadcastConnState();
        startFastRecovery({ restarting: true });
      }
      APP.schedule();
      return;
    }
    case 'output': {
      if (handleOutputEvent(d)) APP.schedulePassive();
      return;
    }
    case 'session': {
      const ns = d.session;
      const sid = ns?.session_id;
      const prev = sid ? S.sessions.get(sid) : null;
      if (sid && (!prev || prev.state !== ns.state)) {
        sessionStateChangedAt.set(sid, Date.now());
      }
      if (sid && (!prev || prev.state !== ns.state || ns.state === 'ended')) {
        const oldTimer = postIdleTimers.get(sid);
        if (oldTimer) {
          clearTimeout(oldTimer);
          postIdleTimers.delete(sid);
        }
        if (ns.state === 'ended') {
          const oldFb = sessionOutputFallbackTimers.get(sid);
          if (oldFb) {
            clearTimeout(oldFb);
            sessionOutputFallbackTimers.delete(sid);
          }
          invalidateTranscriptEtag(sid);
        }
      }
      upsertSession(ns);
      if (sid && prev && prev.state === 'working' && ns.state === 'idle' && S.autoCompactAgyOnIdle?.has(sid)) {
        S.autoCompactAgyOnIdle.delete(sid);
        queueMicrotask(() => compactAgyDbApi(sid));
      }
      if (sid && prev && prev.state !== ns.state && hasOptimisticTurn(sid)) {
        reconcileOptimisticTurns(sid);
        if (sid === currentSession()?.session_id) APP.notifyOutputUpdated(sid);
      }
      pickDefaultSession();
      const activeSid = currentSession()?.session_id;
      if (sid && sid === activeSid && ns.state !== 'ended' && !document.hidden) {
        if (
          !prev
          || prev.state !== ns.state
          || prev.last_message !== ns.last_message
          || prev.last_error !== ns.last_error
          || prev.recovery?.status !== ns.recovery?.status
          || prev.recovery?.attempt !== ns.recovery?.attempt
          || prev.recovery?.next_retry_ms !== ns.recovery?.next_retry_ms
          || prev.transcript_path !== ns.transcript_path
        ) {
          const curTr = S.transcripts.get(sid);
          if (S.conn === 'live' && curTr?.state === 'ok') {
            const oldFb = sessionOutputFallbackTimers.get(sid);
            if (oldFb) clearTimeout(oldFb);
            const fbTimer = setTimeout(() => {
              sessionOutputFallbackTimers.delete(sid);
              const latest = S.sessions.get(sid);
              if (!latest || latest.state === 'ended' || document.hidden) return;
              if (currentSession()?.session_id !== sid) return;
              if (isHostOffline(hostOf(latest))) return;
              loadSessionOutput(latest, { silent: true });
            }, SESSION_OUTPUT_FALLBACK_MS);
            sessionOutputFallbackTimers.set(sid, fbTimer);
          } else {
            loadSessionOutput(ns, { silent: true });
          }
        }
        if (prev && ['working', 'starting'].includes(prev.state) && !['working', 'starting'].includes(ns.state)) {
          const timerId = setTimeout(() => {
            postIdleTimers.delete(sid);
            const latest = S.sessions.get(sid);
            if (!latest || latest.state === 'ended' || document.hidden) return;
            if (currentSession()?.session_id !== sid) return;
            if (isHostOffline(hostOf(latest))) return;
            loadSessionOutput(latest, { silent: true });
          }, 650);
          postIdleTimers.set(sid, timerId);
        }
      }
      break;
    }
    case 'host':
      if (d.host && d.host.id) {
        const prevHost = S.hosts.get(d.host.id);
        S.hosts.set(d.host.id, d.host);
        if (!document.hidden && prevHost && prevHost.status !== 'online' && d.host.status === 'online') {
          const cur = currentSession();
          if (cur && hostOf(cur) === d.host.id && cur.state !== 'ended') {
            loadSessionOutput(cur, { silent: true });
          }
        }
      }
      break;
    case 'pipeline': upsertPipeline(d.pipeline); break;
    case 'attention': S.attention = d.items || []; break;
    case 'disk_alerts':
      S.diskAlerts = Array.isArray(d.alerts) ? d.alerts : [];
      if (d.agy_db_sizes && typeof d.agy_db_sizes === 'object') {
        S.agyDbSizes = new Map(Object.entries(d.agy_db_sizes).map(([k, v]) => [k, Number(v) || 0]));
        const curSid = currentSession()?.session_id;
        if (curSid) APP.patchTelemetryStrip(curSid);
      }
      break;
    case 'notifiers': applyNotifiersSnapshot(d); break;
    case 'migration': {
      const job = d?.job;
      if (job && job.job_id) {
        const prevStatus = S.migrations.get(job.job_id)?.status;
        S.migrations.set(job.job_id, job);
        if (prevStatus !== 'done' && job.status === 'done') {
          if (document.hidden) pendingFullReloadOnVisible = true;
          else loadAll();
        }
      }
      break;
    }
    case 'memories': {
      if (typeof d?.active_count === 'number') S.memoryActiveCount = d.active_count;
      if (d?.sync && typeof d.sync === 'object') S.memorySync = d.sync;
      if (!document.hidden && (UI.view === 'memory' || S.memoriesState === 'ok')) {
        loadMemories({ silent: true });
      }
      break;
    }
    case 'resync':
      if (document.hidden) pendingFullReloadOnVisible = true;
      else syncStateSilent({ refreshActive: true });
      return;
    case 'review': if (!document.hidden) refreshReview(d.review_id); break;
    case 'artifact': if (!document.hidden && d.kind === 'review' && S.reviewsState === 'ok') loadReviews(); break;
    case 'delivery': {
      const r = d.report || {};
      if (r.status === 'unconfirmed' || r.status === 'failed') toast(L(`投递${stateText(r.status)}：${deliveryText(r)}`, `Delivery ${stateText(r.status)}: ${deliveryText(r)}`), 'warn');
      return;
    }
    case 'event': {
      S.activity.unshift(d.event);
      if (S.activity.length > MAX_ACTIVITY) S.activity.length = MAX_ACTIVITY;
      // Activity feed is only rendered inside the session inspector drawer; skip rerenders otherwise.
      if (UI.drawer?.kind === 'session') APP.schedulePassive();
      return;
    }
    default: break;
  }
  APP.schedulePassive();
}

function openLeaderEventSource() {
  clearTimeout(S.reconnectTimer);
  S.reconnectTimer = 0;
  if (S.es) {
    S.es.close();
    S.es = null;
  }
  lastSseConnectAt = Date.now();
  S.conn = 'connecting';
  broadcastConnState();
  const es = new EventSource('/api/events');
  S.es = es;
  es.onopen = () => {
    if (S.es !== es || !isSseLeader()) {
      if (S.es === es) {
        es.close();
        S.es = null;
      }
      return;
    }
    stopFastRecovery();
    S.conn = 'live';
    S.restarting = false;
    S.retry = 0;
    S.healthFails = 0;
    S.lastSseAt = Date.now();
    broadcastConnState();
    broadcastLeaderState();
    if (!uiReloading && !document.hidden && !loadAllInFlight && (Date.now() - S.lastLoad > 1500)) loadAll();
    APP.schedule();
  };
  es.onerror = () => {
    if (S.es !== es || S.restarting || !isSseLeader()) return;
    if (es.readyState === EventSource.CLOSED) {
      S.conn = 'down';
      const wait = RECONNECT_STEPS_MS[Math.min(S.retry++, RECONNECT_STEPS_MS.length - 1)] || MAX_BACKOFF_MS;
      S.reconnectTimer = setTimeout(() => {
        if (isSseLeader()) openLeaderEventSource();
      }, wait);
    } else {
      S.conn = 'connecting';
    }
    broadcastConnState();
    startFastRecovery({ restarting: false });
    APP.schedule();
  };
  for (const t of SSE_TYPES) {
    es.addEventListener(t, (ev) => {
      if (!isSseLeader()) return;
      S.lastSseAt = Date.now();
      let d;
      try { d = JSON.parse(ev.data); } catch { return; }
      postSseMux({ kind: 'sse', type: t, data: d });
      handleEvent(t, d);
    });
  }
}

export function connectSSE({ force = false } = {}) {
  ensureSseMuxInitialized();
  if (!HAS_BC) {
    clearTimeout(sseHiddenCloseTimer);
    sseHiddenCloseTimer = 0;
    openLeaderEventSource();
    return;
  }
  if (sseIsLeader) {
    if (!force && S.es && S.es.readyState === EventSource.OPEN && S.conn === 'live') {
      broadcastLeaderState();
      return;
    }
    openLeaderEventSource();
    return;
  }
  const now = Date.now();
  const lease = readSseLease();
  const hasActiveLeader = sseLeaderKnown || isLeaseValid(lease, now);
  if (!hasActiveLeader && !force) {
    contendForLeadership();
    return;
  }
  lastSseConnectAt = now;
  postSseMux({ kind: 'reconnect', id: TAB_ID, force: Boolean(force) });
  clearTimeout(sseReconnectWaitTimer);
  sseReconnectWaitTimer = setTimeout(() => {
    sseReconnectWaitTimer = 0;
    if (!sseIsLeader) {
      becomeLeaderAndConnect();
    }
  }, SSE_RECONNECT_ACK_MS);
}

const modelsInFlight = new Set();
const MODELS_CLIENT_TTL_MS = 120_000;

export async function loadModels(hostId = 'local', { force = false } = {}) {
  const hid = (hostId && String(hostId).trim()) || 'local';
  if (modelsInFlight.has(hid)) return S.modelsByHost.get(hid) || null;
  if (!force) {
    const lastTs = S.modelsFetchedAt.get(hid) || 0;
    if (S.modelsByHost.has(hid) && lastTs && Date.now() - lastTs < MODELS_CLIENT_TTL_MS) {
      return S.modelsByHost.get(hid);
    }
  }
  modelsInFlight.add(hid);
  S.modelsLoading.add(hid);
  if (UI.modal === 'model-switch' || UI.modal === 'spawn') APP.schedule();
  try {
    const params = {};
    if (hid !== 'local') params.host = hid;
    if (force) params.refresh = 1;
    const path = Object.keys(params).length ? `/api/models${qs(params)}` : '/api/models';
    const data = await api('GET', path);
    if (data && typeof data === 'object') {
      S.modelsByHost.set(hid, data);
      S.modelsFetchedAt.set(hid, Date.now());
      if (hid === 'local') S.models = data;
      APP.schedule();
      return data;
    }
  } catch (e) { console.warn('GET /api/models fallback', hid, e); } finally {
    modelsInFlight.delete(hid);
    S.modelsLoading.delete(hid);
    if (UI.modal === 'model-switch' || UI.modal === 'spawn') APP.schedule();
  }
  return null;
}

export async function loadTmuxSessions(hostId = 'local') {
  const hid = (hostId && String(hostId).trim()) || 'local';
  if (tmuxSessInFlight.has(hid)) return S.tmuxSessionsByHost.get(hid) || null;
  if (isHostOffline(hid)) return S.tmuxSessionsByHost.get(hid) || null;
  tmuxSessInFlight.add(hid);
  if (UI.modal === 'spawn') APP.schedule();
  try {
    const path = hid === 'local' ? '/api/tmux/sessions' : `/api/tmux/sessions${qs({ host: hid })}`;
    const data = await api('GET', path);
    if (Array.isArray(data?.sessions)) {
      S.tmuxSessionsByHost.set(hid, data.sessions);
      if (hid === 'local') S.tmuxSessions = data.sessions;
      APP.schedule();
      return data.sessions;
    }
    return null;
  } catch (e) {
    console.warn('GET /api/tmux/sessions failed', hid, e);
    return null;
  } finally {
    tmuxSessInFlight.delete(hid);
    if (UI.modal === 'spawn') APP.schedule();
  }
}

function isMissingRouteError(e) {
  return e instanceof ApiError && (e.status === 405 || (e.status === 404 && /no such route/i.test(e.message || '')));
}

export async function loadNotifiers({ silent = false } = {}) {
  try {
    const data = await api('GET', '/api/notifiers');
    const changed = applyNotifiersSnapshot(data);
    if (changed || !silent) {
      if (silent) APP.schedulePassive();
      else APP.schedule();
    }
    return data;
  } catch (e) {
    if (silent) {
      console.warn('GET /api/notifiers failed', e);
      return null;
    }
    throw e;
  }
}

export async function muteNotifiersApi({ target = 'all', minutes, until_ms, indefinite } = {}) {
  const cleanTarget = String(target || 'all').trim() || 'all';
  const body = { target: cleanTarget };
  if (indefinite === true) {
    body.indefinite = true;
  } else {
    if (minutes !== undefined) body.minutes = minutes;
    if (until_ms !== undefined) body.until_ms = until_ms;
  }
  try {
    return await api('POST', '/api/notifiers/mute', body);
  } catch (e) {
    if (isMissingRouteError(e)) {
      if (cleanTarget === 'all' || cleanTarget === 'feishu-default') {
        const legacyBody = {};
        if (indefinite === true) {
          legacyBody.indefinite = true;
        } else {
          if (minutes !== undefined) legacyBody.minutes = minutes;
          if (until_ms !== undefined) legacyBody.until_ms = until_ms;
        }
        try {
          return await api('POST', '/api/feishu/mute', legacyBody);
        } catch (legacyErr) {
          if (isMissingRouteError(legacyErr)) {
            throw new ApiError(
              'unavailable',
              L('当前 daemon 未启用 Web 通知静音接口', 'Web notification mute API is not enabled on this daemon'),
              legacyErr.status,
            );
          }
          throw legacyErr;
        }
      }
      throw new ApiError(
        'unavailable',
        L('当前 daemon 暂不支持按单渠道静音，请升级或选择「全部通知渠道」', 'This daemon version does not support per-channel mute yet; upgrade or select "All channels"'),
        e.status,
      );
    }
    if (e instanceof ApiError && e.status === 404) {
      loadNotifiers({ silent: true });
    }
    throw e;
  }
}

export async function testNotifierApi(id, text) {
  const cleanId = String(id || '').trim();
  if (!cleanId) {
    throw new ApiError('bad_request', L('缺少通知渠道 ID', 'Missing notification channel ID'), 400);
  }
  try {
    return await api('POST', `/api/notifiers/${enc(cleanId)}/test`, { text });
  } catch (e) {
    if (cleanId === 'feishu-default' && isMissingRouteError(e)) {
      return api('POST', '/api/feishu/test', { text });
    }
    throw e;
  }
}

export async function loadSyncOverview({ silent = true } = {}) {
  try {
    const res = await api('GET', '/api/sync');
    const next = {
      available: Boolean(res?.available),
      version: typeof res?.version === 'string' && res.version ? res.version : null,
      syncs: Array.isArray(res?.syncs) ? res.syncs : [],
    };
    const changed = syncOverviewSig(S.sync) !== syncOverviewSig(next);
    S.sync = next;
    if (changed || !silent) {
      if (silent) APP.schedulePassive();
      else APP.schedule();
    }
    return next;
  } catch (e) {
    if (!silent) throw e;
    console.warn('GET /api/sync failed', e);
    return null;
  }
}

function upsertLocalSyncSnapshot(snap) {
  if (!snap || !snap.id) return;
  const rest = (S.sync?.syncs || []).filter((x) => x && x.id !== snap.id);
  S.sync = {
    available: S.sync?.available ?? true,
    version: S.sync?.version ?? null,
    syncs: [...rest, snap],
  };
}

export async function createSyncApi({ session_id, local_path, remote_path = undefined, extra_ignores = undefined }) {
  const sid = String(session_id || '').trim();
  const localDir = String(local_path || '').trim();
  if (!sid || !localDir) return undefined;
  return act(`sync-create:${sid}`, async () => {
    const body = { session_id: sid, local_path: localDir };
    const rem = remote_path ? String(remote_path).trim() : '';
    if (rem) body.remote_path = rem;
    if (Array.isArray(extra_ignores) && extra_ignores.length) body.extra_ignores = extra_ignores;
    const snap = await api('POST', '/api/sync', body);
    upsertLocalSyncSnapshot(snap);
    if (S.sync?.available) await loadSyncOverview({ silent: true });
    return snap;
  }, L('已绑定 Mutagen 双向同步', 'Mutagen two-way sync attached'));
}

export async function pauseSyncApi(syncId) {
  const id = String(syncId || '').trim();
  if (!id) return undefined;
  return act(`sync-pause:${id}`, async () => {
    const snap = await api('POST', `/api/sync/${enc(id)}/pause`, {});
    upsertLocalSyncSnapshot(snap);
    if (S.sync?.available) await loadSyncOverview({ silent: true });
    return snap;
  }, L('已暂停双向同步', 'Paused Mutagen sync'));
}

export async function resumeSyncApi(syncId) {
  const id = String(syncId || '').trim();
  if (!id) return undefined;
  return act(`sync-resume:${id}`, async () => {
    const snap = await api('POST', `/api/sync/${enc(id)}/resume`, {});
    upsertLocalSyncSnapshot(snap);
    if (S.sync?.available) await loadSyncOverview({ silent: true });
    return snap;
  }, L('已恢复双向同步', 'Resumed Mutagen sync'));
}

export async function flushSyncApi(syncId) {
  const id = String(syncId || '').trim();
  if (!id) return undefined;
  return act(`sync-flush:${id}`, async () => {
    const snap = await api('POST', `/api/sync/${enc(id)}/flush`, {});
    upsertLocalSyncSnapshot(snap);
    if (S.sync?.available) await loadSyncOverview({ silent: true });
    return snap;
  }, L('已触发双向同步刷新', 'Flushed Mutagen sync'));
}

export async function deleteSyncApi(syncId) {
  const id = String(syncId || '').trim();
  if (!id) return undefined;
  return act(`sync-del:${id}`, async () => {
    const res = await api('DELETE', `/api/sync/${enc(id)}`);
    S.sync = {
      available: S.sync?.available ?? false,
      version: S.sync?.version ?? null,
      syncs: (S.sync?.syncs || []).filter((x) => x && x.id !== id),
    };
    if (S.sync?.available) await loadSyncOverview({ silent: true });
    return res;
  }, L('已解绑双向同步', 'Detached Mutagen sync'));
}

export async function loadSlashCommands(agent, hostId = 'local') {
  if (!agent || agent === 'shell' || !AGENTS.includes(agent)) return;
  const ag = agent;
  const hid = (hostId && String(hostId).trim()) || 'local';
  const key = `${hid}:${ag}`;
  if (S.slashCmds.has(key) || S.slashFetching.has(key)) return;
  S.slashFetching.add(key);
  try {
    const data = await api('GET', `/api/slash-commands${qs({ agent: ag, host: hid === 'local' ? undefined : hid })}`);
    const list = Array.isArray(data?.commands) ? data.commands : [];
    if (list.length) {
      const hasStarfane = list.some((c) => c.group === 'starfane');
      S.slashCmds.set(key, hasStarfane ? list : [...list, ...starfaneSlash()]);
      if (UI.slash.open && UI.wsShell?.comp?.ta && UI.wsShell.comp.agent === ag && (UI.wsShell.comp.hostId || 'local') === hid) {
        APP.updateSlashFromInput(UI.wsShell.comp.ta, ag, hid);
      }
      if (UI.wsShell?.comp?.agent === ag && (UI.wsShell.comp.hostId || 'local') === hid) {
        UI.wsShell.comp.syncSlashHighlight?.();
      }
    }
  } catch { /* fallback to built-in slash list */ } finally {
    S.slashFetching.delete(key);
  }
}

export async function pollHealth({ fromRecovery = false } = {}) {
  if (document.hidden && !isSseLeader()) return;
  if (document.hidden && S.loaded) return;
  if (healthInFlight) return;
  healthInFlight = true;
  const prevFails = S.healthFails;
  const prevVer = S.version;
  const prevAuth = S.authNeeded;
  const prevRestarting = S.restarting;
  const prevUptimeMs = S.uptimeMs;
  const prevUpMin = S.uptimeMs != null ? Math.floor(S.uptimeMs / 60000) : -1;
  const prevHubRtt = S.hubRttMs;
  let warmFollowup = false;
  try {
    const t0 = performance.now();
    const r = await api('GET', '/api/health', undefined, { timeoutMs: HEALTH_TIMEOUT_MS });
    const sampleMs = Math.max(0, performance.now() - t0);
    recordHubRttSample(sampleMs);
    warmFollowup = isRemoteWebClient() && S.hubRttSamples === 1;
    if (setLang(r.lang)) {
      S.slashCmds.clear();
      APP.rerender();
    }
    S.healthFails = 0;
    S.restarting = false;
    S.version = r.version || S.version;
    S.uptimeMs = r.uptime_ms ?? null;
    if (typeof r.auth_enabled === 'boolean') {
      S.authEnabled = r.auth_enabled;
      if (!r.auth_enabled) S.authNeeded = false;
    }
    if (checkUiHash(r?.ui_hash)) return;
    const restarted = prevRestarting || (prevUptimeMs != null && r.uptime_ms != null && r.uptime_ms < prevUptimeMs);
    const sseSilent = S.conn === 'live' && S.lastSseAt > 0 && (Date.now() - S.lastSseAt) > 45000;
    const sseNotLive = S.conn !== 'live';
    const recentlyConnecting = S.conn === 'connecting'
      && (
        !isSseLeader()
          ? (sseLeaderKnown && (Date.now() - lastSseConnectAt) < 1200)
          : (S.es && S.es.readyState === EventSource.CONNECTING && (Date.now() - lastSseConnectAt) < 1200)
      );
    if (restarted) {
      console.warn('daemon restarted, reconnecting SSE and reloading state');
      stopFastRecovery();
      connectSSE({ force: true });
      loadAll();
    } else {
      if ((sseNotLive && !recentlyConnecting) || sseSilent) {
        if (sseSilent) console.warn('SSE heartbeat silent for >45s, reconnecting SSE');
        connectSSE();
      }
      if (S.conn === 'live') stopFastRecovery();
      if (!S.loaded && !loadAllInFlight) loadAll();
    }
  } catch {
    if (!S.restarting) S.healthFails++;
    if (!fromRecovery && S.healthFails >= 1) startFastRecovery({ restarting: false });
  } finally {
    healthInFlight = false;
  }
  const nextUpMin = S.uptimeMs != null ? Math.floor(S.uptimeMs / 60000) : -1;
  if (warmFollowup && !fromRecovery) {
    setTimeout(() => {
      if (!document.hidden) pollHealth({ fromRecovery: true });
    }, 600);
  }
  if (S.healthFails !== prevFails || S.restarting !== prevRestarting || S.version !== prevVer || S.authNeeded !== prevAuth || nextUpMin !== prevUpMin || S.hubRttMs !== prevHubRtt) {
    APP.schedulePassive();
  }
}

export function refreshActiveOnResume() {
  checkSseLeadership();
  const recentlyConnecting = S.conn === 'connecting'
    && (
      !isSseLeader()
        ? (sseLeaderKnown && (Date.now() - lastSseConnectAt) < 2000)
        : (S.es && S.es.readyState === EventSource.CONNECTING && (Date.now() - lastSseConnectAt) < 2000)
    );
  if (!recentlyConnecting && (S.conn !== 'live' || (S.lastSseAt > 0 && (Date.now() - S.lastSseAt) > 45000))) {
    connectSSE();
  }
  if (S.loaded && UI.view === 'workspace') {
    const s = currentSession();
    if (s && s.state !== 'ended' && !isHostOffline(hostOf(s))) {
      sessionPollAt.set(s.session_id, Date.now());
      loadSessionOutput(s, { silent: true, force: true });
    }
  }
}

const SSE_LIVE_BUSY_POLL_MS = 20_000;
const SSE_LIVE_IDLE_LOCAL_POLL_MS = 45_000;
const SSE_LIVE_IDLE_REMOTE_POLL_MS = 45_000;
const IDLE_READING_POLL_MS = 12000;
const REMOTE_BUSY_POLL_MIN_MS = 4500;
const REMOTE_BUSY_POLL_MAX_MS = 10000;
const REMOTE_RTT_POLL_MULT = 12;
const REMOTE_IDLE_POLL_MS = 15000;
const RECENTLY_SETTLED_MS = 15000;
const POLL_JITTER_SLOP_MS = 250;

export function pollActivePreview() {
  if (document.hidden || !S.loaded || !UI.autoRefreshPreview || UI.view !== 'workspace') return;
  const s = currentSession();
  if (!s || s.state === 'ended') return;
  const isReadingView = s.agent !== 'shell' && UI.outputMode === 'reading';
  // Only pause automatic preview polling on scrollback in raw/shell mode; reading mode preserves scrollTop.
  const vp = !isReadingView ? (UI.wsShell?.vp || $('.term-viewport')) : null;
  if (vp && (vp.scrollHeight - vp.scrollTop - vp.clientHeight > 120)) return;
  const hid = hostOf(s);
  const hostRec = S.hosts.get(hid);
  if (hid !== 'local' && hostRec?.status === 'offline') return;
  const tr = S.transcripts.get(s.session_id);
  const pv = s.pane ? S.previews.get(pvKeyOf(s.pane)) : null;
  if (trInFlight.has(s.session_id) || (s.pane && pvInFlight.has(pvKeyOf(s.pane)))) return;

  const now = Date.now();
  const sseLive = S.conn === 'live';
  const isBusy = ['working', 'starting', 'needs_permission', 'needs_input', 'error'].includes(s.state)
    || (!sseLive && hid === 'local' && Boolean(s.discovered_only))
    || (!sseLive && isReadingView && sessionNeedsLiveTail(s, tr));
  const isRecentlySettled = (now - (sessionStateChangedAt.get(s.session_id) || 0)) < RECENTLY_SETTLED_MS;
  const hasTranscript = isReadingView && tr?.state === 'ok' && tr?.source === 'transcript';
  const lastActivity = Math.max(
    sessionPollAt.get(s.session_id) || 0,
    hasTranscript ? (tr?.updatedMs || 0) : (pv?.updatedMs || 0),
  );

  let intervalMs = 0;
  if (sseLive && isReadingView && !tr?.unsupported) {
    intervalMs = (isBusy || isRecentlySettled)
      ? SSE_LIVE_BUSY_POLL_MS
      : (hid !== 'local' ? SSE_LIVE_IDLE_REMOTE_POLL_MS : SSE_LIVE_IDLE_LOCAL_POLL_MS);
  } else if (hid !== 'local') {
    const rtt = typeof hostRec?.rtt_ms === 'number' && Number.isFinite(hostRec.rtt_ms) ? hostRec.rtt_ms : 0;
    intervalMs = (isBusy || isRecentlySettled)
      ? Math.max(REMOTE_BUSY_POLL_MIN_MS, Math.min(REMOTE_BUSY_POLL_MAX_MS, rtt * REMOTE_RTT_POLL_MULT))
      : REMOTE_IDLE_POLL_MS;
  } else if (isReadingView && !(isBusy || isRecentlySettled)) {
    intervalMs = IDLE_READING_POLL_MS;
  }

  if (intervalMs > 0 && lastActivity && (now - lastActivity) < Math.max(0, intervalMs - POLL_JITTER_SLOP_MS)) return;
  sessionPollAt.set(s.session_id, now);
  loadSessionOutput(s, { silent: true });
}

const metricsInFlight = new Map();

export async function loadSessionMetricsApi(sid) {
  if (!sid) return null;
  if (metricsInFlight.has(sid)) return metricsInFlight.get(sid);
  const p = (async () => {
    try {
      const m = await api('GET', `/api/sessions/${enc(sid)}/metrics`);
      if (m && typeof m === 'object') {
        const cur = S.sessions.get(sid);
        if (cur) {
          S.sessions.set(sid, { ...cur, metrics: m });
          bumpSessionsRev();
          APP.schedule();
        }
      }
      return m;
    } catch {
      return null;
    } finally {
      metricsInFlight.delete(sid);
    }
  })();
  metricsInFlight.set(sid, p);
  return p;
}

export async function migratePreflightApi(sessionId, body) {
  return api('POST', `/api/sessions/${enc(sessionId)}/migrate/preflight`, body);
}

export async function startMigrateSessionApi(sessionId, body) {
  const job = await api('POST', `/api/sessions/${enc(sessionId)}/migrate`, body);
  if (job && job.job_id) {
    S.migrations.set(job.job_id, job);
    APP.schedulePassive();
  }
  return job;
}

export async function getMigrationJobApi(jobId) {
  const job = await api('GET', `/api/migrations/${enc(jobId)}`);
  if (job && job.job_id) {
    const prevStatus = S.migrations.get(job.job_id)?.status;
    S.migrations.set(job.job_id, job);
    if (prevStatus !== 'done' && job.status === 'done') {
      loadAll();
    }
    APP.schedulePassive();
  }
  return job;
}

let hostBackupsStatusInFlight = false;
export async function loadHostBackupsStatus({ silent = true } = {}) {
  if (hostBackupsStatusInFlight && silent) return null;
  hostBackupsStatusInFlight = true;
  try {
    const res = await api('GET', '/api/tmux/backups/status');
    const list = Array.isArray(res?.hosts) ? res.hosts : (Array.isArray(res) ? res : []);
    const next = new Map();
    for (const item of list) {
      if (item && item.host_id) next.set(item.host_id, item);
    }
    const changed = hostBackupsDiffSig(S.hostBackups) !== hostBackupsDiffSig(next);
    S.hostBackups = next;
    if (changed || !silent) {
      if (silent) APP.schedulePassive();
      else APP.schedule();
    }
    return list;
  } catch (e) {
    if (!silent) throw e;
    if (!isMissingRouteError(e)) {
      console.warn('GET /api/tmux/backups/status failed', e);
    }
    return null;
  } finally {
    hostBackupsStatusInFlight = false;
  }
}

export async function listHostBackupsApi(hostId = 'local', { silent = false } = {}) {
  const hid = (hostId && String(hostId).trim()) || 'local';
  const busyKey = `backups-list:${hid}`;
  if (!silent) {
    UI.busy.add(busyKey);
    APP.schedule();
  }
  try {
    const res = await api('GET', `/api/tmux/backups${qs({ host_id: hid })}`);
    const list = Array.isArray(res?.backups) ? res.backups : [];
    if (!UI.backupHostId || UI.backupHostId === hid) {
      UI.backupSnapshots = list;
    }
    if (silent) APP.schedulePassive();
    else APP.schedule();
    return list;
  } catch (e) {
    if (!silent) toast(errText(e), 'err');
    else if (!isMissingRouteError(e)) console.warn('GET /api/tmux/backups failed', hid, e);
    return null;
  } finally {
    if (!silent) {
      UI.busy.delete(busyKey);
      APP.schedule();
    }
  }
}

export async function backupHostTmuxApi({ force = true, hostId = null, allHosts = false } = {}) {
  const hid = (hostId && String(hostId).trim()) || (UI.backupHostId || 'local');
  const busyKey = allHosts ? 'backup:all' : `backup:${hid}`;
  return act(busyKey, async () => {
    const body = { force: Boolean(force) };
    if (allHosts) body.all_hosts = true;
    else body.host_id = hid;
    const res = await api('POST', '/api/tmux/backup', body, { timeoutMs: 45000 });
    await loadHostBackupsStatus({ silent: true });
    if (UI.modal === 'backup' && (UI.backupHostId || hid)) {
      await listHostBackupsApi(UI.backupHostId || hid, { silent: true });
    }
    APP.schedule();
    return res;
  }, (res) => {
    if (allHosts && Array.isArray(res?.hosts)) {
      const okCnt = res.saved_count ?? res.hosts.filter((x) => !x.error).length;
      const failCnt = res.failed_count ?? res.hosts.filter((x) => x.error).length;
      if (failCnt > 0) {
        return {
          msg: L(`全主机快照完成：${okCnt} 成功，${failCnt} 失败`, `Multi-host backup: ${okCnt} succeeded, ${failCnt} failed`),
          kind: 'warn',
        };
      }
      return {
        msg: L(`已为 ${res.hosts.length} 台主机完成重启前快照`, `Captured pre-reboot snapshot across ${res.hosts.length} host(s)`),
        kind: 'ok',
      };
    }
    const name = hostDisplayName(res?.host_id || hid);
    if (res?.error) {
      return { msg: L(`${name} 快照失败：${res.error}`, `${name} backup failed: ${res.error}`), kind: 'err' };
    }
    if (res?.saved === false) {
      return {
        msg: L(`${name} 已有最新一致快照（${res.resumable_agent_count ?? 0} 个可恢复 Agent）`, `${name} snapshot unchanged (${res.resumable_agent_count ?? 0} resumable)`),
        kind: 'ok',
      };
    }
    return {
      msg: L(
        `已保存 ${name} 快照（${res?.session_count ?? 0} 会话 · 可恢复 ${res?.resumable_agent_count ?? 0}）`,
        `Saved ${name} snapshot (${res?.session_count ?? 0} sessions · ${res?.resumable_agent_count ?? 0} resumable)`,
      ),
      kind: 'ok',
    };
  });
}

export async function restoreHostTmuxApi({
  hostId = null,
  file = null,
  restoreAgents = true,
  restoreMode = 'preserve',
  dryRun = false,
} = {}) {
  const hid = (hostId && String(hostId).trim()) || (UI.backupHostId || 'local');
  const busyKey = dryRun ? `restore-dry:${hid}` : `restore:${hid}`;
  return act(busyKey, async () => {
    const body = {
      host_id: hid,
      restore_agents: restoreAgents !== false,
      restore_mode: restoreMode || 'preserve',
      dry_run: Boolean(dryRun),
    };
    if (file && String(file).trim()) body.file = String(file).trim();
    const rep = await api('POST', '/api/tmux/restore', body, { timeoutMs: 60000 });
    UI.backupLastReport = { hostId: hid, report: rep };
    if (dryRun) {
      APP.schedule();
    } else {
      await loadAll();
      if (UI.modal === 'backup') {
        await listHostBackupsApi(hid, { silent: true });
      }
      APP.schedule();
    }
    return rep;
  }, (rep) => {
    const rest = rep?.restored_sessions?.length || 0;
    const zjRest = rep?.restored_zellij_sessions?.length || 0;
    const skip = (rep?.skipped_sessions?.length || 0) + (rep?.skipped_zellij_sessions?.length || 0);
    const agents = rep?.resumed_agents?.length || 0;
    const totalRest = rest + zjRest;
    if (dryRun) {
      return {
        msg: L(
          `预览完成：将恢复 ${totalRest} 个会话、${agents} 个 Agent（跳过 ${skip} 个已存在）`,
          `Dry run: would restore ${totalRest} session(s), ${agents} agent(s) (${skip} skipped)`,
        ),
        kind: 'ok',
      };
    }
    return {
      msg: L(
        `已恢复 ${totalRest} 个会话、${agents} 个 Agent${skip ? `（跳过 ${skip} 个已存在）` : ''}`,
        `Restored ${totalRest} session(s), ${agents} agent(s)${skip ? ` (${skip} skipped)` : ''}`,
      ),
      kind: (rep?.warnings?.length || rep?.zellij_warnings?.length) ? 'warn' : 'ok',
    };
  });
}

export function recoveryContinueApi(sessionId) {
  if (!sessionId) return Promise.resolve(undefined);
  return act(`rec-cont:${sessionId}`, async () => {
    const res = await api('POST', `/api/sessions/${enc(sessionId)}/recovery/continue`, {});
    if (res?.session?.session_id) upsertSession(res.session);
    syncStateSilent({ refreshActive: true });
    return res;
  }, L('已发送 continue 继续会话', 'Sent continue to resume session'));
}

export function recoveryCancelApi(sessionId) {
  if (!sessionId) return Promise.resolve(undefined);
  return act(`rec-cancel:${sessionId}`, async () => {
    const updated = await api('POST', `/api/sessions/${enc(sessionId)}/recovery/cancel`, {});
    if (updated?.session_id) upsertSession(updated);
    syncStateSilent();
    return updated;
  }, L('已取消自动重试', 'Auto-retry cancelled'));
}

export async function loadMemories({ silent = false } = {}) {
  if (!silent && !S.memories.length) {
    S.memoriesState = 'loading';
    APP.schedule();
  }
  const params = new URLSearchParams();
  if (UI.memQuery.trim()) params.set('q', UI.memQuery.trim());
  if (UI.memScope) params.set('scope', UI.memScope);
  if (UI.memProject) params.set('project', UI.memProject);
  if (UI.memSource) params.set('source', UI.memSource);
  if (UI.memHost) params.set('host', UI.memHost);
  if (UI.memTag) params.set('tag', UI.memTag);
  if (UI.memShowArchived) params.set('include_archived', '1');
  params.set('limit', '120');
  try {
    const d = await api('GET', `/api/memories?${params.toString()}`);
    S.memories = Array.isArray(d?.items) ? d.items : [];
    if (d?.stats && typeof d.stats === 'object') {
      S.memoriesStats = d.stats;
      if (typeof d.stats.active === 'number') S.memoryActiveCount = d.stats.active;
    }
    if (d?.sync && typeof d.sync === 'object') {
      S.memorySync = d.sync;
    }
    S.memoriesState = 'ok';
    S.memoriesErr = null;
  } catch (e) {
    S.memoriesState = 'err';
    S.memoriesErr = errText(e);
  }
  APP.schedule();
}

export function createMemoryApi(payload) {
  return act('mem-save', async () => {
    const res = await api('POST', '/api/memories', payload);
    await loadMemories({ silent: true });
    return res;
  }, (res) => (
    res?.deduplicated
      ? L('检测到相同内容，已复用现有记忆', 'Duplicate matched — existing memory reused')
      : L('记忆已保存到 starfane.db', 'Memory saved to starfane.db')
  ));
}

export function updateMemoryApi(id, patch, okMsg = L('记忆已更新', 'Memory updated')) {
  return act(`mem-upd:${id}`, async () => {
    const res = await api('PATCH', `/api/memories/${enc(id)}`, patch);
    await loadMemories({ silent: true });
    return res;
  }, okMsg);
}

export function deleteMemoryApi(id, hard = true, hasSourceFile = false) {
  return act(`mem-del:${id}`, async () => {
    const res = await api('DELETE', `/api/memories/${enc(id)}?hard=${hard ? 1 : 0}`);
    await loadMemories({ silent: true });
    return res;
  }, hard
    ? (hasSourceFile
      ? L('已删除并记录墓碑（原磁盘文件保留，后台不再重复导入）', 'Deleted & tombstoned (source file untouched)')
      : L('记忆已永久删除', 'Memory deleted'))
    : L('记忆已归档', 'Memory archived'));
}

export function syncLocalMemoriesApi() {
  return act('mem-sync', async () => {
    const d = await api('POST', '/api/memories/sync', {});
    if (d?.sync && typeof d.sync === 'object') S.memorySync = d.sync;
    await loadMemories({ silent: true });
    return d?.result || {};
  }, (res) => (
    (res?.inserted || res?.updated)
      ? L(
        `本机核心记忆同步完成：新增 ${res.inserted || 0} 条，更新 ${res.updated || 0} 条`,
        `Synced local memories: ${res.inserted || 0} new, ${res.updated || 0} updated`,
      )
      : L(
        `本机核心记忆已是最新（监听 ${res?.watched_candidates || 0} 个记忆源）`,
        `Local memories up to date (${res?.watched_candidates || 0} sources watched)`,
      )
  ));
}

export function scanMemoryImportApi() {
  return act('mem-scan', async () => {
    const rep = await api('POST', '/api/memories/import/scan', {});
    UI.memImport = rep || null;
    UI.memImportFilter = 'all';
    const nextSel = new Set();
    for (const c of (rep?.candidates || [])) {
      if (c.status === 'new' && !c.is_rollout_summary) {
        nextSel.add(c.candidate_id);
      }
    }
    UI.memImportSelected = nextSel;
    UI.memImportExpanded = new Set();
    return rep;
  });
}

export function applyMemoryImportApi(candidateIds, overwriteUpdated = true) {
  return act('mem-import-apply', async () => {
    const res = await api('POST', '/api/memories/import/apply', {
      candidate_ids: candidateIds,
      overwrite_updated: Boolean(overwriteUpdated),
    });
    UI.memImport = null;
    UI.memImportSelected = new Set();
    UI.modal = null;
    await loadMemories({ silent: true });
    return res;
  }, (res) => L(
    `导入完成：新增 ${res?.inserted || 0} 条，更新 ${res?.updated || 0} 条，跳过重复 ${res?.skipped_duplicate || 0} 条`,
    `Imported ${res?.inserted || 0} new, ${res?.updated || 0} updated, ${res?.skipped_duplicate || 0} duplicate skipped`,
  ));
}

export async function pullRemoteMemoriesApi({ host_id, dry_run = true, overwrite_updated = false }) {
  const mp = UI.memPullModal;
  if (mp) {
    mp.busy = true;
    mp.err = '';
  }
  const busyKey = dry_run ? 'mem-pull-scan' : 'mem-pull-apply';
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const res = await api('POST', '/api/memories/pull-remote', {
      host_id,
      dry_run: Boolean(dry_run),
      overwrite_updated: Boolean(overwrite_updated),
    });
    if (mp) mp.report = res || null;
    if (!dry_run) {
      await loadMemories({ silent: true });
      toast(L(
        `已从 ${hostDisplayName(host_id)} 导入 ${res?.imported_count || 0} 条记忆`,
        `Imported ${res?.imported_count || 0} memories from ${hostDisplayName(host_id)}`,
      ), 'ok');
    }
    APP.schedule();
    return res;
  } catch (e) {
    if (mp) mp.err = errText(e);
    toast(L(`远端记忆操作失败：${errText(e)}`, `Remote memory pull failed: ${errText(e)}`), 'err');
    APP.schedule();
    return null;
  } finally {
    if (mp) mp.busy = false;
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function exportMemoryManagedBlockApi({ host_id = 'local', target_file = 'agents', scope = 'shared', dry_run = true }) {
  const me = UI.memExportModal;
  if (me) {
    me.busy = true;
    me.err = '';
  }
  const busyKey = dry_run ? 'mem-exp-preview' : 'mem-exp-write';
  UI.busy.add(busyKey);
  APP.schedule();
  try {
    const res = await api('POST', '/api/memories/export-block', {
      host_id,
      target_file,
      scope,
      dry_run: Boolean(dry_run),
    });
    if (me) me.report = res || null;
    if (!dry_run) {
      toast(L(
        `已安全写入受控规则块至 ${res?.target_path || target_file}（共 ${res?.entries_included || 0} 条）`,
        `Wrote managed memory block to ${res?.target_path || target_file} (${res?.entries_included || 0} entries)`,
      ), 'ok');
    }
    APP.schedule();
    return res;
  } catch (e) {
    if (me) me.err = errText(e);
    toast(L(`导出规则块失败：${errText(e)}`, `Managed-block export failed: ${errText(e)}`), 'err');
    APP.schedule();
    return null;
  } finally {
    if (me) me.busy = false;
    UI.busy.delete(busyKey);
    APP.schedule();
  }
}

export async function loadSkillsInventoryApi({ refresh = false, silent = false } = {}) {
  S.skillsState = 'loading';
  S.skillsErr = '';
  APP.schedule();
  try {
    const inv = await api('GET', `/api/skills/inventory${refresh ? '?refresh=1' : ''}`);
    S.skillsInventory = inv || null;
    S.skillsState = 'ok';
    APP.schedule();
    return inv;
  } catch (e) {
    S.skillsState = 'err';
    S.skillsErr = errText(e);
    if (!silent) toast(L(`扫描跨机 Skills 失败：${errText(e)}`, `Failed to scan skills: ${errText(e)}`), 'err');
    APP.schedule();
    return null;
  }
}

export async function diffSkillApi(payload) {
  const sm = UI.skillModal;
  if (!sm) return null;
  sm.diffLoading = true;
  sm.diffErr = '';
  sm.diff = null;
  APP.schedule();
  try {
    const rep = await api('POST', '/api/skills/diff', payload);
    if (UI.skillModal && UI.skillModal.skillName === payload.skill_name) {
      UI.skillModal.diff = rep || null;
    }
    APP.schedule();
    return rep;
  } catch (e) {
    if (UI.skillModal) UI.skillModal.diffErr = errText(e);
    APP.schedule();
    return null;
  } finally {
    if (UI.skillModal) UI.skillModal.diffLoading = false;
    APP.schedule();
  }
}

export async function syncSkillApi(payload) {
  const sm = UI.skillModal;
  if (sm) {
    sm.syncErr = '';
    sm.syncResult = null;
  }
  UI.busy.add('skill-sync');
  APP.schedule();
  try {
    const res = await api('POST', '/api/skills/sync', payload);
    if (UI.skillModal) UI.skillModal.syncResult = res || null;
    const okCnt = (res?.results || []).filter((r) => r.ok).length;
    const failCnt = (res?.results || []).length - okCnt;
    toast(
      failCnt === 0
        ? L(`已成功同步 Skill「${payload.skill_name}」到 ${okCnt} 台机器`, `Synced skill "${payload.skill_name}" to ${okCnt} host(s)`)
        : L(`同步完成：${okCnt} 成功，${failCnt} 失败`, `Sync finished: ${okCnt} ok, ${failCnt} failed`),
      failCnt === 0 ? 'ok' : 'warn',
    );
    await loadSkillsInventoryApi({ refresh: true, silent: true });
    if (UI.skillModal?.previewTarget) {
      diffSkillApi({
        skill_name: payload.skill_name,
        source_host: payload.source_host,
        target_host: UI.skillModal.previewTarget,
        target_root: payload.target_root,
      });
    }
    APP.schedule();
    return res;
  } catch (e) {
    if (UI.skillModal) UI.skillModal.syncErr = errText(e);
    toast(L(`同步 Skill 失败：${errText(e)}`, `Failed to sync skill: ${errText(e)}`), 'err');
    APP.schedule();
    return null;
  } finally {
    UI.busy.delete('skill-sync');
    APP.schedule();
  }
}

function applySkillsPolicyLocally(policy) {
  if (!S.skillsInventory || !policy) return;
  const rules = Array.isArray(policy.rules) ? policy.rules : [];
  const nextSkills = (S.skillsInventory.skills || []).map((row) => ({
    ...row,
    auto_sync_enabled: rules.some((r) => r.enabled && (r.skill_name === '*' || r.skill_name === row.name)),
  }));
  S.skillsInventory = {
    ...S.skillsInventory,
    policy,
    skills: nextSkills,
  };
}

export async function saveSkillsPolicyApi(policy) {
  const prevInv = S.skillsInventory;
  // Optimistic instant update so toggling manual/auto or per-skill rules reacts in <1ms
  applySkillsPolicyLocally(policy);
  UI.busy.add('skills-policy');
  APP.rerender();
  try {
    const saved = await api('PUT', '/api/skills/policy', policy);
    applySkillsPolicyLocally(saved || policy);
    toast(
      saved?.mode === 'auto'
        ? L('已切换为自动同步模式（仅同步勾选的 Skill）', 'Switched to Auto-Sync mode (opted-in skills only)')
        : L('已切换为手动按需同步模式（带 Diff 确认）', 'Switched to Manual on-demand mode (with Diff)'),
      'ok',
    );
    APP.rerender();
    return saved;
  } catch (e) {
    if (prevInv) S.skillsInventory = prevInv;
    toast(L(`保存 Skills 同步策略失败：${errText(e)}`, `Failed to save skills policy: ${errText(e)}`), 'err');
    APP.rerender();
    return null;
  } finally {
    UI.busy.delete('skills-policy');
    APP.rerender();
  }
}

export async function probeNetworkApi(opts = {}) {
  const suffix = opts?.refresh ? '?refresh=1' : '';
  return api('GET', `/api/network/probe${suffix}`);
}

export function createPairTicketApi({ baseUrl, tokenScope, ttlSecs } = {}) {
  return api('POST', '/api/pair/create', {
    ...(baseUrl ? { base_url: baseUrl } : {}),
    ...(tokenScope ? { token_scope: tokenScope } : {}),
    ...(Number.isFinite(ttlSecs) ? { ttl_secs: ttlSecs } : {}),
  });
}

export async function redeemPairTicketApi({ code, secret } = {}) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), REQUEST_TIMEOUT_MS);
  let res;
  try {
    res = await fetch('/api/pair/redeem', {
      method: 'POST',
      credentials: 'same-origin',
      signal: ctl.signal,
      headers: {
        Accept: 'application/json',
        'Content-Type': 'application/json',
      },
      body: JSON.stringify({
        ...(code ? { code } : {}),
        ...(secret ? { secret } : {}),
      }),
    });
  } catch (e) {
    throw new ApiError(
      'unavailable',
      e.name === 'AbortError'
        ? L('配对请求超时', 'Pairing request timed out')
        : L(`无法连接控制台（${e.message}）`, `Cannot reach console (${e.message})`),
      0,
    );
  } finally {
    clearTimeout(timer);
  }
  let env = null;
  try {
    env = await res.json();
  } catch (err) {
    console.debug('non-JSON pairing response:', err);
    env = null;
  }
  if (!res.ok || !env || env.ok === false) {
    throw new ApiError(
      env?.error?.code || 'internal',
      env?.error?.message || `HTTP ${res.status}`,
      res.status,
    );
  }
  return env.data !== undefined ? env.data : env;
}

// ---------------------------------------------------------------------------
// Git Diff & Active Dev Ports APIs
// ---------------------------------------------------------------------------

export async function loadSessionGitDiffApi(sessionId, { file = '', context = 3 } = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) throw new Error('missing sessionId');
  const query = qs({
    file: file ? String(file).trim() : undefined,
    context: Number.isFinite(context) ? context : 3,
  });
  return api('GET', `/api/sessions/${enc(sid)}/git-diff${query}`);
}

export async function loadCheckpoints(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  const prev = S.checkpoints.get(sid)?.data || null;
  S.checkpoints.set(sid, { state: 'loading', data: prev });
  APP.schedule();
  try {
    const data = await api('GET', `/api/sessions/${enc(sid)}/checkpoints`);
    S.checkpoints.set(sid, { state: 'ok', data });
    APP.schedule();
    return data;
  } catch (e) {
    S.checkpoints.set(sid, { state: 'err', err: errText(e), data: prev });
    APP.schedule();
    return null;
  }
}

export async function switchSessionModelApi(sessionId, payload = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) return { ok: false, error: 'missing session_id' };
  UI.modelSwitchErr = '';
  UI.modelSwitchNeedsFresh = false;
  try {
    return await act(`switch-model:${sid}`, async () => {
      const res = await api('POST', `/api/sessions/${enc(sid)}/model`, payload);
      if (res?.session) upsertSession(res.session);
      await syncStateSilent({ refreshActive: true });
      APP.closeModal();
      const baseMsg = res?.mode === 'inplace_slash'
        ? L('已热切换模型与思考强度（0 重启）', 'Switched model/effort in-place (zero restart)')
        : res?.mode === 'lossless_resume'
          ? L('已无损切换模型并恢复原会话', 'Switched model and resumed conversation')
          : res?.mode === 'suspended_config'
            ? L('已更新休眠模型配置（下次唤醒生效）', 'Updated suspended model config (applies on Wake)')
            : L('当前模型配置未变化', 'Model configuration unchanged');
      const fullMsg = res?.saved_global_default
        ? `${baseMsg} · ${L('已同步至本机 AGY 全局默认', 'Saved as local AGY default')}`
        : baseMsg;
      toast(fullMsg, 'ok');
      APP.schedule();
      return { ok: true, data: res };
    });
  } catch (err) {
    const msg = errText(err);
    UI.modelSwitchErr = msg;
    if (msg.includes('no_resumable_id')) {
      UI.modelSwitchNeedsFresh = true;
    }
    APP.schedule();
    return { ok: false, error: msg };
  }
}

export async function rewindSessionApi(sessionId, payload = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) return null;
  UI.rewindErr = '';
  try {
    return await act(`rewind:${sid}`, async () => {
      const res = await api('POST', `/api/sessions/${enc(sid)}/rewind`, payload);
      if (res?.switch_to_raw) {
        UI.outputMode = 'raw';
        const cur = S.sessions.get(sid);
        if (cur?.pane) {
          loadPreview(cur.pane, { mode: pvModeOf(cur.pane), silent: false, force: true });
          setTimeout(() => loadPreview(cur.pane, { mode: pvModeOf(cur.pane), silent: true, force: true }), 350);
        }
        APP.closeModal();
        APP.schedule();
        return res;
      }
      if (res?.new_session_id) {
        if (typeof res.draft_prompt === 'string' && res.draft_prompt) {
          UI.drafts.set(`ws:msg:${res.new_session_id}`, res.draft_prompt);
        }
        if (res.context_handoff_pending) {
          markPendingRewindHandoff(res.new_session_id, res.new_pane_id);
        }
        UI.outputMode = 'reading';
        await syncStateSilent({ refreshActive: true });
        APP.closeModal();
        APP.openSession(res.new_session_id);
        return res;
      }
      if (res?.strategy === 'inplace') {
        UI.outputMode = 'reading';
        UI.forceScrollBottomSid = sid;
        if (typeof res.draft_prompt === 'string' && res.draft_prompt) {
          UI.drafts.set(`ws:msg:${sid}`, res.draft_prompt);
          UI.composerExpanded = false;
          if (UI.wsShell?.comp?.sid === sid && UI.wsShell?.comp?.ta) {
            UI.wsShell.comp.ta.value = res.draft_prompt;
            UI.wsShell.comp.ta.style.height = 'auto';
            UI.wsShell.comp.ta.dispatchEvent(new Event('input', { bubbles: true }));
          }
        }
        S.transcripts.delete(sid);
        invalidateTranscriptEtag(sid);
        loadTranscript(sid, { silent: false, force: true });
        const cur = S.sessions.get(sid);
        if (cur?.pane) {
          loadPreview(cur.pane, { mode: pvModeOf(cur.pane), silent: true, force: true });
        }
      }
      await syncStateSilent({ refreshActive: true });
      APP.closeModal();
      loadCheckpoints(sid);
      APP.schedule();
      if (res?.strategy === 'inplace' && typeof res.draft_prompt === 'string' && res.draft_prompt) {
        requestAnimationFrame(() => {
          const ta = UI.wsShell?.comp?.sid === sid ? UI.wsShell.comp.ta : null;
          if (ta && !ta.disabled) {
            ta.focus({ preventScroll: true });
            const end = ta.value.length;
            ta.setSelectionRange(end, end);
          }
        });
      }
      return res;
    }, (r) => {
      if (r?.switch_to_raw) {
        if (r.navigated_to_turn) {
          return r.mode === 'both'
            ? L('已回滚代码并定位到原生 /rewind 目标轮次，核对后点上方「↵ 确认」即可', 'Code restored & /rewind positioned at target turn; click Enter to confirm')
            : L('已打开原生 /rewind 并定位到目标轮次，核对后点上方「↵ 确认」即可', 'Opened native /rewind at target turn; click Enter to confirm');
        }
        return r.mode === 'both'
          ? L('已回滚代码并打开原生 /rewind 菜单，可用上方方向/确认键选择', 'Restored code and opened native /rewind menu')
          : L('已在终端打开原生 /rewind 菜单，可用上方方向/确认键选择', 'Opened native TUI /rewind menu');
      }
      if (r?.strategy === 'inplace') {
        return r.mode === 'both'
          ? L('已回滚代码并原地回溯对话至该轮之前（原提问已填回输入框）', 'Restored code and rewound conversation in-place (prompt refilled in composer)')
          : L('已原地回溯对话至该轮之前（原提问已填回输入框）', 'Rewound conversation in-place (prompt refilled in composer)');
      }
      if (r?.new_session_id) {
        return r.mode === 'both'
          ? L('已回滚工作区代码并在新会话中回溯上下文（原 Prompt 已填回输入框）', 'Restored code and rewound conversation into new session')
          : L('已在新会话中回溯对话上下文（原 Prompt 已填回输入框）', 'Rewound conversation into clean continuation session');
      }
      return L(
        `已恢复 ${r?.restored_files ?? 0} 个文件、清理 ${r?.removed_files ?? 0} 个新增文件（已保留自动备份）`,
        `Restored ${r?.restored_files ?? 0} file(s) and removed ${r?.removed_files ?? 0} added file(s) (backup saved)`,
      );
    });
  } catch (e) {
    UI.rewindErr = errText(e);
    APP.schedule();
    throw e;
  }
}

export async function loadSessionPortsApi(sessionId, { refresh = false } = {}) {
  const sid = String(sessionId || '').trim();
  if (!sid) throw new Error('missing sessionId');
  const query = qs({ refresh: refresh ? 1 : undefined });
  return api('GET', `/api/sessions/${enc(sid)}/ports${query}`);
}

export async function sendInputApi(sessionId, rawText) {
  const sid = String(sessionId || '').trim();
  const text = String(rawText || '').trim();
  if (!sid || !text) return null;

  const s = S.sessions.get(sid);
  const curTr = S.transcripts.get(sid);
  const useOptimistic = Boolean(s && s.agent !== 'shell' && !curTr?.unsupported && UI.outputMode === 'reading');
  let optNonce = null;
  if (useOptimistic) {
    const optEntry = addOptimisticTurn(sid, {
      text,
      rawBefore: text,
      attachments: [],
    });
    optNonce = optEntry?.nonce || null;
    APP.notifyOutputUpdated(sid);
  }

  try {
    const r = await api('POST', '/api/dispatch', {
      target: { type: 'session', id: sid },
      text,
      interactive: true,
    });
    const delivered = Boolean(r && (r.status === 'delivered' || r.status === 'sent'));
    if (!delivered) {
      if (optNonce) {
        removeOptimisticTurn(sid, optNonce);
        APP.notifyOutputUpdated(sid);
      }
      return r;
    }
    if (useOptimistic && optNonce) {
      updateOptimisticTurnStatus(sid, optNonce, 'sent');
      reconcileOptimisticTurns(sid, S.transcripts.get(sid));
      APP.notifyOutputUpdated(sid);
    }
    const refreshLatest = () => {
      const latest = S.sessions.get(sid) || s;
      if (latest) loadSessionOutput(latest, { silent: true });
    };
    setTimeout(refreshLatest, 650);
    setTimeout(refreshLatest, 2000);
    return r;
  } catch (e) {
    if (optNonce) {
      removeOptimisticTurn(sid, optNonce);
      APP.notifyOutputUpdated(sid);
    }
    throw e;
  }
}

export function searchSessionsApi({ q = '', hostId = '', agent = '', includeEnded = false, limit = 40 } = {}) {
  return api('GET', `/api/sessions/search${qs({
    q,
    host_id: hostId || undefined,
    agent: agent || undefined,
    include_ended: includeEnded ? 1 : 0,
    limit,
  })}`);
}

export function fetchSessionFilesApi(sessionId, { q = '', limit = 40 } = {}) {
  if (!sessionId) return Promise.resolve({ items: [], total_indexed: 0, truncated: false, source: 'none' });
  return api('GET', `/api/sessions/${enc(sessionId)}/files${qs({ q, limit })}`, undefined, { timeoutMs: 5000 });
}

export function fetchAgentVersionsApi({ host = '', refresh = false } = {}) {
  return api('GET', `/api/agents/versions${qs({
    host: host || undefined,
    refresh: refresh ? 1 : undefined,
  })}`, undefined, { timeoutMs: 20000 });
}

export function startAgentUpgradeApi(payload) {
  return api('POST', '/api/agents/upgrade', payload, { timeoutMs: 20000 });
}

export function getAgentUpgradeJobApi(jobId) {
  return api('GET', `/api/agents/upgrades/${enc(jobId)}`, undefined, { timeoutMs: 8000 });
}

export function rolloverPrepareApi(sid) {
  return api('POST', `/api/sessions/${enc(String(sid || '').trim())}/rollover/prepare`, {});
}

export function rolloverRefineApi(sid, body = {}, { signal } = {}) {
  return api('POST', `/api/sessions/${enc(String(sid || '').trim())}/rollover/refine`, body, signal ? { signal } : {});
}

export function rolloverExecuteApi(sid, body = {}) {
  return api('POST', `/api/sessions/${enc(String(sid || '').trim())}/rollover`, body);
}
