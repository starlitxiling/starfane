// starfane web console — reactive state store, host helpers, and module callback registry
import {
  AGENTS,
  AGENT_AUTO_TMUX_SESSION,
  AGENT_DISPLAY,
  COLLAPSED_KEY,
  FALLBACK_MODELS,
  FOCUS_MODE_KEY,
  GLYPH_MODE_KEY,
  GROUPS_INIT_KEY,
  NON_TMUX_GROUP,
  NON_TMUX_OPEN_KEY,
  OUTLINE_COLLAPSED_KEY,
  PREVIEW_LINES,
  QUOTA_DISPLAY_KEY,
  SHOW_ALL_SUSPENDED_KEY,
  SPAWN_PREFS_KEY,
  STATE_PRIO,
  TERM_WRAP_KEY,
  THEME_KEY,
  TRANSCRIPT_LIMIT,
  fallbackSlash,
  isIndefiniteMute,
  stageLabel,
  starfaneSlash,
  stateLabel,
} from './constants.js';
import { L } from './i18n.js';

export function customAgentSpec(id) {
  const key = String(id || '').trim().toLowerCase();
  if (!key) return null;
  return (S.customAgents || []).find((c) => String(c?.id || '').toLowerCase() === key) || null;
}

export function allSpawnableAgents() {
  const out = [...AGENTS];
  for (const c of S.customAgents || []) {
    const id = String(c?.id || '').trim();
    if (id && !out.includes(id)) out.push(id);
  }
  return out;
}

export function sessionAgentId(s) {
  if (!s) return 'claude';
  if (typeof s === 'string') return s || 'claude';
  return (typeof s.custom_agent === 'string' && s.custom_agent.trim()) ? s.custom_agent.trim() : (s.agent || 'claude');
}

export function agentDisplayName(idOrSession) {
  const id = sessionAgentId(idOrSession);
  const spec = customAgentSpec(id);
  if (spec?.display_name) return spec.display_name;
  return AGENT_DISPLAY[id] || id || 'Agent';
}

export function loadSpawnPrefs() {
  try {
    const o = JSON.parse(localStorage.getItem(SPAWN_PREFS_KEY) || '{}');
    const validAgents = allSpawnableAgents();
    return {
      last_agent: validAgents.includes(o.last_agent) ? o.last_agent : 'claude',
      by_agent: o.by_agent && typeof o.by_agent === 'object' ? o.by_agent : {},
    };
  } catch {
    return { last_agent: 'claude', by_agent: {} };
  }
}

export function saveSpawnPrefs(agent, patch) {
  try {
    const p = loadSpawnPrefs();
    p.last_agent = agent;
    p.by_agent[agent] = { ...(p.by_agent[agent] || {}), ...patch };
    localStorage.setItem(SPAWN_PREFS_KEY, JSON.stringify(p));
  } catch { /* ignore storage quota errors */ }
}

export function loadCollapsedGroups() {
  try {
    const raw = localStorage.getItem(COLLAPSED_KEY);
    const set = raw ? new Set(JSON.parse(raw)) : new Set();
    if (localStorage.getItem(NON_TMUX_OPEN_KEY) !== '1') set.add(NON_TMUX_GROUP);
    return set;
  } catch {
    return new Set([NON_TMUX_GROUP]);
  }
}

const COLLAPSED_HOSTS_KEY = 'starfane_collapsed_hosts';

export function loadCollapsedHosts() {
  try {
    const raw = localStorage.getItem(COLLAPSED_HOSTS_KEY);
    return raw ? new Set(JSON.parse(raw)) : new Set();
  } catch {
    return new Set();
  }
}

export function saveCollapsedHosts() {
  try {
    localStorage.setItem(COLLAPSED_HOSTS_KEY, JSON.stringify([...UI.collapsedHosts]));
  } catch { /* ignore */ }
}

export function saveCollapsedGroups() {
  try {
    localStorage.setItem(COLLAPSED_KEY, JSON.stringify([...UI.collapsedGroups]));
    localStorage.setItem(GROUPS_INIT_KEY, '1');
  } catch { /* ignore */ }
}

function loadShowAllSuspended() {
  try {
    return localStorage.getItem(SHOW_ALL_SUSPENDED_KEY) === '1';
  } catch {
    return false;
  }
}

export function setShowAllSuspended(val) {
  UI.showAllSuspended = Boolean(val);
  try {
    localStorage.setItem(SHOW_ALL_SUSPENDED_KEY, UI.showAllSuspended ? '1' : '0');
  } catch { /* ignore */ }
}

const QUOTA_DISPLAY_MODES = new Set(['auto', 'agy', 'codex', 'dsh', 'both', 'all']);

function loadQuotaDisplayMode() {
  try {
    const v = localStorage.getItem(QUOTA_DISPLAY_KEY);
    return QUOTA_DISPLAY_MODES.has(v) ? v : 'auto';
  } catch {
    return 'auto';
  }
}

export function setQuotaDisplayMode(mode) {
  const next = QUOTA_DISPLAY_MODES.has(mode) ? mode : 'auto';
  UI.quotaDisplayMode = next;
  try {
    localStorage.setItem(QUOTA_DISPLAY_KEY, next);
  } catch { /* ignore */ }
  APP.schedule();
}

function loadGlyphMode() {
  try {
    const v = localStorage.getItem(GLYPH_MODE_KEY);
    return v === 'compat' || v === 'raw' || v === 'auto' ? v : 'auto';
  } catch {
    return 'auto';
  }
}

function loadTermWrap() {
  try {
    return localStorage.getItem(TERM_WRAP_KEY) === '1';
  } catch {
    return false;
  }
}

export function loadTabFocusMode() {
  try { return sessionStorage.getItem(FOCUS_MODE_KEY) === '1'; } catch { return false; }
}

export function saveTabFocusMode(on) {
  try {
    if (on) sessionStorage.setItem(FOCUS_MODE_KEY, '1');
    else sessionStorage.removeItem(FOCUS_MODE_KEY);
  } catch { /* ignore */ }
}

export function workspaceHash(sid = '', focus = UI.focusMode, mode = '') {
  const baseHash = `#/workspace${sid ? `/${enc(sid)}` : ''}`;
  const params = [];
  if (focus) params.push('focus=1');
  if (mode === 'raw' || mode === 'reading') params.push(`mode=${mode}`);
  return params.length ? `${baseHash}?${params.join('&')}` : baseHash;
}

export const WINDOW_ZOOM_MIN = 70;
export const WINDOW_ZOOM_MAX = 160;
export const WINDOW_ZOOM_STEP = 5;
export const WINDOW_ZOOM_DEFAULT = 100;
export const WINDOW_ZOOM_SESSION_KEY = 'sf_window_zoom';
export const SCREEN_ZOOM_KEY_PREFIX = 'sf_screen_zoom_';
export const INTERCEPT_ZOOM_KEYS_KEY = 'sf_intercept_zoom_keys';

export function clampWindowZoom(raw, fallback = WINDOW_ZOOM_DEFAULT) {
  if (raw === null || raw === undefined || typeof raw === 'boolean') return fallback;
  if (typeof raw === 'string' && raw.trim() === '') return fallback;
  const n = Number(raw);
  if (!Number.isFinite(n)) return fallback;
  const stepped = Math.round(n / WINDOW_ZOOM_STEP) * WINDOW_ZOOM_STEP;
  return Math.min(WINDOW_ZOOM_MAX, Math.max(WINDOW_ZOOM_MIN, stepped));
}

export function computeScreenZoomKey(win = typeof window !== 'undefined' ? window : null) {
  const w = Number(win?.screen?.width) || 0;
  const h = Number(win?.screen?.height) || 0;
  const dpr = Number(win?.devicePixelRatio) || 1;
  return `${w}x${h}@${Math.round(dpr * 100)}`;
}

export function loadInterceptZoomKeys() {
  try {
    return localStorage.getItem(INTERCEPT_ZOOM_KEYS_KEY) !== '0';
  } catch {
    return true;
  }
}

function parseQueryZoomOverride(searchStr, hashStr) {
  const candidates = [];
  if (typeof searchStr === 'string' && searchStr.includes('zoom=')) {
    candidates.push(searchStr.startsWith('?') ? searchStr.slice(1) : searchStr);
  }
  if (typeof hashStr === 'string') {
    const qIdx = hashStr.indexOf('?');
    if (qIdx >= 0 && hashStr.slice(qIdx + 1).includes('zoom=')) {
      candidates.push(hashStr.slice(qIdx + 1));
    }
  }
  for (const qsStr of candidates) {
    try {
      const val = new URLSearchParams(qsStr).get('zoom');
      if (val !== null && val.trim() !== '' && Number.isFinite(Number(val.trim()))) {
        return clampWindowZoom(val);
      }
    } catch { /* ignore malformed search */ }
  }
  return null;
}

export function applyWindowZoomDom(zoomPct = WINDOW_ZOOM_DEFAULT) {
  const z = clampWindowZoom(zoomPct);
  const factor = Number((z / 100).toFixed(4));
  const root = typeof document !== 'undefined' ? document.documentElement : null;
  if (root) {
    if (root.style && typeof root.style.setProperty === 'function') {
      root.style.setProperty('--sf-ui-zoom', String(factor));
    }
    if (root.dataset) {
      root.dataset.windowZoom = String(z);
    }
  }
  return factor;
}

export const S = {
  conn: 'connecting',
  restarting: false,
  windowZoom: WINDOW_ZOOM_DEFAULT,
  windowZoomFactor: 1,
  interceptZoomKeys: loadInterceptZoomKeys(),
  healthFails: 0,
  version: '',
  uiHash: '',
  uiUpdateAvailable: false,
  uiUpdateHash: '',
  uptimeMs: null,
  hubRttMs: null,
  hubRttSamples: 0,
  lastSeq: 0,
  lastLoad: 0,
  lastSseAt: 0,
  loaded: false,
  loadError: null,
  authEnabled: true,
  authNeeded: false,
  retry: 0,
  es: null,
  reconnectTimer: 0,
  sessions: new Map(),
  sessionsRev: 0,
  hosts: new Map(),
  pipelines: new Map(),
  pipelinesRev: 0,
  attention: [],
  diskAlerts: [],
  agyDbSizes: new Map(),
  autoCompactAgyOnIdle: new Set(),
  models: null,
  modelsByHost: new Map(),
  modelsFetchedAt: new Map(),
  modelsLoading: new Set(),
  tmuxSessions: [],
  tmuxSessionsByHost: new Map(),
  terminalFont: '',
  slashCmds: new Map(),
  slashFetching: new Set(),
  reviews: new Map(),
  reviewsState: 'idle',
  reviewsErr: null,
  precision: null,
  precisionState: 'idle',
  precisionErr: null,
  artifacts: new Map(),
  handoffs: new Map(),
  previews: new Map(),
  transcripts: new Map(),
  liveTails: new Map(),
  todayUsage: null,
  usage: null,
  usageDays: 14,
  usageState: 'idle',
  usageErr: null,
  usageSelDate: null,
  quotaHost: 'local',
  quotaByHost: new Map(),
  quotaLoading: new Set(),
  quotaErrByHost: new Map(),
  codexThreadsByHost: new Map(),
  codexThreadsState: new Map(),
  codexThreadsErr: new Map(),
  codexDoctorByHost: new Map(),
  codexDoctorFetchedAt: new Map(),
  codexDoctorLoading: new Set(),
  activity: [],
  muteUntil: Number(localStorage.getItem('starfane_mute_until') || 0),
  channelMutes: {},
  notifiers: [],
  notifiersLoaded: false,
  feishuDiagnostics: null,
  agentPolicies: {},
  customAgents: [],
  autoSpawnedIds: new Set(),
  checkpoints: new Map(),
  discoveryPolicy: {
    global_auto_suspend_idle_mins: 0,
    auto_spawned_idle_suspend_mins: 20,
    auto_spawned_suspended_archive_hours: 12,
    auto_spawned_max_awake_idle_per_host: 6,
  },
  sync: { available: false, version: null, syncs: [] },
  migrations: new Map(),
  hostBackups: new Map(),
  hostConfigs: [],
  hostConfigsState: 'idle',
  sshCandidates: [],
  sshCandidatesState: 'idle',
  sshCandidatesErr: '',
  memories: [],
  memoryActiveCount: 0,
  memorySync: null,
  memoriesStats: {
    total: 0,
    active: 0,
    archived: 0,
    pinned: 0,
    sync_locked: 0,
    global_count: 0,
    project_count: 0,
    note_count: 0,
    projects: [],
    tags: [],
    by_source: {},
  },
  memoriesState: 'idle',
  memoriesErr: null,
  skillsInventory: null,
  skillsState: 'idle',
  skillsErr: '',
};

const THEME_MEDIA = typeof window.matchMedia === 'function'
  ? window.matchMedia('(prefers-color-scheme: dark)')
  : null;

export function loadThemePref() {
  try {
    const raw = localStorage.getItem(THEME_KEY);
    if (raw === 'dark' || raw === 'light') return raw;
  } catch (err) {
    console.debug('theme storage read skipped:', err);
  }
  return 'auto';
}

export function resolveTheme(pref) {
  if (pref === 'dark' || pref === 'light') return pref;
  return THEME_MEDIA?.matches ? 'dark' : 'light';
}

const INIT_THEME_PREF = loadThemePref();

export const UI = {
  themePref: INIT_THEME_PREF,
  theme: resolveTheme(INIT_THEME_PREF),
  view: 'workspace',
  arg: null,
  modal: null,
  usageTab: 'tokens',
  quotaDisplayMode: loadQuotaDisplayMode(),
  spawnTab: 'new',
  codexHistoryQuery: '',
  codexHistoryArchived: false,
  drawer: null,
  renameHostId: null,
  machineModal: {
    mode: 'add',
    editHostId: '',
    kind: 'ssh',
    advancedOpen: false,
    confirmDelete: false,
    preflight: null,
    preflightBusy: false,
    err: '',
    sshSearch: '',
    sshSelected: new Set(),
    batchBusy: false,
    batchMsg: '',
  },
  backupHostId: null,
  backupMode: 'preserve',
  backupFile: '',
  backupLastReport: null,
  backupSnapshots: [],
  suspendFreshSessionId: null,
  cleanupScope: null,
  cleanupConfirmClose: false,
  cleanupPolicyIdleMins: null,
  cleanupPolicyArchiveHours: null,
  cleanupPolicyCap: null,
  rewindSessionId: null,
  rewindTurnIndex: null,
  rewindCheckpointId: null,
  rewindNotifyAgent: true,
  rewindErr: '',
  rollover: null,
  modelSwitchSessionId: null,
  modelSwitchErr: '',
  modelSwitchNeedsFresh: false,
  spawnMissingDir: null,
  spawnErr: '',
  migrateSessionId: null,
  migratePreflight: null,
  migratePreflightLoading: false,
  migrateJobId: null,
  migrateErr: '',
  selSession: null,
  composerMode: 'direct',
  composerExpanded: false,
  mobileComposerToolsOpen: false,
  outputMode: 'reading',
  autoRefreshPreview: true,
  autoConfirm: true,
  showSystemWakes: false,
  showEnded: false,
  showAllSuspended: loadShowAllSuspended(),
  agentFilter: '',
  pipeFilter: 'all',
  revTab: 'reports',
  precAgent: '',
  selStage: {},
  parsePreviews: {},
  drafts: new Map(),
  attachments: new Map(),
  optimisticTurns: new Map(),
  pendingRewindHandoffs: new Map(),
  forceScrollBottomSid: null,
  busy: new Set(),
  open: new Set(),
  trLimit: new Map(),
  pvLines: new Map(),
  loadingEarlierSid: null,
  loadingEarlierPane: null,
  drawerPvLines: 1000,
  termGlyphMode: loadGlyphMode(),
  termWrap: loadTermWrap(),
  promptWriteIn: new Map(),
  slash: { open: false, start: 0, end: 0, query: '', items: [], idx: 0 },
  collapsedGroups: loadCollapsedGroups(),
  collapsedHosts: loadCollapsedHosts(),
  groupsInited: !!localStorage.getItem(GROUPS_INIT_KEY),
  outlineCollapsed: localStorage.getItem(OUTLINE_COLLAPSED_KEY) === '1',
  focusMode: loadTabFocusMode(),
  mobileSessionsOpen: false,
  jumpLockUntil: 0,
  themeMenu: false,
  muteMenu: false,
  muteTarget: 'all',
  muteCustomVal: '45',
  muteCustomUnit: 'm',
  muteTimeVal: '',
  feishuDiagOpen: false,
  memTab: 'memories',
  memQuery: '',
  skillsQuery: '',
  skillsFilter: 'all',
  skillModal: null,
  memPullModal: null,
  memExportModal: null,
  memScope: '',
  memProject: '',
  memSource: '',
  memHost: '',
  memTag: '',
  memShowArchived: false,
  memExpanded: new Set(),
  memConfirmDeleteId: null,
  memEditor: null,
  memImport: null,
  memImportFilter: 'all',
  memImportSelected: new Set(),
  memImportExpanded: new Set(),
  memImportOverwrite: true,
  quotaResetConfirm: null,
  quotaResetBusyKey: '',
  wsShell: null,
  topShell: null,
};

export const resolvedTheme = () => resolveTheme(UI.themePref);

export const systemTheme = () => (THEME_MEDIA?.matches ? 'dark' : 'light');

export function applyTheme(pref = UI.themePref, { persist = true } = {}) {
  const cleanPref = pref === 'dark' || pref === 'light' ? pref : 'auto';
  const nextTheme = resolveTheme(cleanPref);
  UI.themePref = cleanPref;
  UI.theme = nextTheme;
  const root = document.documentElement;
  if (root) {
    root.dataset.theme = nextTheme;
    root.dataset.themePref = cleanPref;
  }
  const meta = document.querySelector?.('meta[name="theme-color"]');
  if (meta) meta.setAttribute('content', nextTheme === 'dark' ? '#141413' : '#FAF9F6');
  if (persist) {
    try {
      if (cleanPref === 'auto') localStorage.removeItem(THEME_KEY);
      else localStorage.setItem(THEME_KEY, cleanPref);
    } catch (err) {
      console.debug('theme storage write skipped:', err);
    }
  }
  return nextTheme;
}

export function toggleTheme({ resetAuto = false } = {}) {
  if (resetAuto) return applyTheme('auto', { persist: true });
  return applyTheme(resolvedTheme() === 'dark' ? 'light' : 'dark', { persist: true });
}

if (THEME_MEDIA) {
  const onSystemThemeChange = () => {
    if (UI.themePref === 'auto') applyTheme('auto', { persist: false });
    if (UI.themePref === 'auto' || UI.themeMenu) APP.rerender();
  };
  if (typeof THEME_MEDIA.addEventListener === 'function') {
    THEME_MEDIA.addEventListener('change', onSystemThemeChange);
  } else if (typeof THEME_MEDIA.addListener === 'function') {
    THEME_MEDIA.addListener(onSystemThemeChange);
  }
}

export function windowZoomFactor() {
  return Number.isFinite(S.windowZoomFactor) && S.windowZoomFactor > 0
    ? S.windowZoomFactor
    : ((Number(S.windowZoom) || WINDOW_ZOOM_DEFAULT) / 100);
}

export function initWindowZoom({ search, hash, win } = {}) {
  S.interceptZoomKeys = loadInterceptZoomKeys();
  const w = win || (typeof window !== 'undefined' ? window : null);
  const searchStr = search !== undefined
    ? search
    : (w?.location?.search ?? (typeof location !== 'undefined' ? location.search : ''));
  const hashStrVal = hash !== undefined
    ? hash
    : (w?.location?.hash ?? (typeof location !== 'undefined' ? location.hash : ''));
  const screenKey = computeScreenZoomKey(w);
  const queryOverride = parseQueryZoomOverride(searchStr, hashStrVal);
  let z = WINDOW_ZOOM_DEFAULT;

  if (queryOverride !== null) {
    z = queryOverride;
    try { sessionStorage.setItem(WINDOW_ZOOM_SESSION_KEY, String(z)); } catch { /* ignore */ }
    try { localStorage.setItem(SCREEN_ZOOM_KEY_PREFIX + screenKey, String(z)); } catch { /* ignore */ }
  } else {
    let sessRaw = null;
    try { sessRaw = sessionStorage.getItem(WINDOW_ZOOM_SESSION_KEY); } catch { /* ignore */ }
    if (sessRaw !== null && sessRaw.trim() !== '' && Number.isFinite(Number(sessRaw.trim()))) {
      z = clampWindowZoom(sessRaw);
      try { sessionStorage.setItem(WINDOW_ZOOM_SESSION_KEY, String(z)); } catch { /* ignore */ }
    } else {
      let screenRaw = null;
      try { screenRaw = localStorage.getItem(SCREEN_ZOOM_KEY_PREFIX + screenKey); } catch { /* ignore */ }
      if (screenRaw !== null && screenRaw.trim() !== '' && Number.isFinite(Number(screenRaw.trim()))) {
        z = clampWindowZoom(screenRaw);
      }
      try { sessionStorage.setItem(WINDOW_ZOOM_SESSION_KEY, String(z)); } catch { /* ignore */ }
    }
  }

  S.windowZoom = z;
  S.windowZoomFactor = applyWindowZoomDom(z);
  return z;
}

export function setWindowZoom(nextZoom, { persistScreen = true, win } = {}) {
  const z = clampWindowZoom(nextZoom, S.windowZoom || WINDOW_ZOOM_DEFAULT);
  const changed = S.windowZoom !== z;
  S.windowZoom = z;
  S.windowZoomFactor = applyWindowZoomDom(z);
  try {
    sessionStorage.setItem(WINDOW_ZOOM_SESSION_KEY, String(z));
  } catch { /* ignore */ }
  if (persistScreen) {
    const screenKey = computeScreenZoomKey(win);
    try {
      localStorage.setItem(SCREEN_ZOOM_KEY_PREFIX + screenKey, String(z));
    } catch { /* ignore */ }
  }
  if (changed) {
    APP.onWindowZoomChanged?.(z);
    APP.schedule();
  }
  return z;
}

export function stepWindowZoom(steps = 1, opts = {}) {
  const delta = (Number(steps) || 0) * WINDOW_ZOOM_STEP;
  return setWindowZoom((S.windowZoom || WINDOW_ZOOM_DEFAULT) + delta, opts);
}

export function resetWindowZoom(opts = {}) {
  return setWindowZoom(WINDOW_ZOOM_DEFAULT, opts);
}

export function setInterceptZoomKeys(enabled) {
  const next = Boolean(enabled);
  S.interceptZoomKeys = next;
  try {
    localStorage.setItem(INTERCEPT_ZOOM_KEYS_KEY, next ? '1' : '0');
  } catch { /* ignore */ }
  APP.schedule();
  return next;
}

export function formatWindowZoomToast(z = S.windowZoom) {
  const clean = clampWindowZoom(z);
  return clean === WINDOW_ZOOM_DEFAULT
    ? L('当前窗口缩放: 100% (Ctrl+0 重置)', 'Window zoom: 100% (Ctrl+0 reset)')
    : L(`当前窗口缩放: ${clean}% (Ctrl+0 重置)`, `Window zoom: ${clean}% (Ctrl+0 reset)`);
}

export function handleWindowZoomKeydown(e, { onZoomChange, win } = {}) {
  if (!e || !S.interceptZoomKeys || e.isComposing) return false;
  if (!(e.ctrlKey || e.metaKey) || e.altKey) return false;
  const key = String(e.key || '');
  const code = String(e.code || '');
  let action = null;
  if (key === '+' || key === '=' || code === 'Equal' || code === 'NumpadAdd') {
    action = 'in';
  } else if (key === '-' || key === '_' || code === 'Minus' || code === 'NumpadSubtract') {
    action = 'out';
  } else if (!e.shiftKey && (key === '0' || code === 'Digit0' || code === 'Numpad0')) {
    action = 'reset';
  }
  if (!action) return false;
  e.preventDefault?.();
  const prev = S.windowZoom;
  const next = action === 'in'
    ? stepWindowZoom(1, { win })
    : action === 'out'
      ? stepWindowZoom(-1, { win })
      : resetWindowZoom({ win });
  if (typeof onZoomChange === 'function') onZoomChange(next, prev, action);
  return true;
}

export function createWindowZoomWheelHandler({ threshold = 40, onZoomChange, win } = {}) {
  let accum = 0;
  let lastTs = 0;
  return function onWindowZoomWheel(e) {
    if (!e || !S.interceptZoomKeys || !e.ctrlKey || e.altKey) return false;
    e.preventDefault?.();
    const rawDy = Number(e.deltaY);
    if (!Number.isFinite(rawDy) || rawDy === 0) return true;
    const mode = Number(e.deltaMode) || 0;
    const dy = mode === 1 ? rawDy * 16 : mode === 2 ? rawDy * 120 : rawDy;
    const now = Number.isFinite(e.timeStamp) && e.timeStamp > 0 ? e.timeStamp : Date.now();
    if ((now - lastTs) > 350 || (accum !== 0 && Math.sign(accum) !== Math.sign(dy))) {
      accum = 0;
    }
    lastTs = now;
    accum += dy;
    if (Math.abs(accum) >= threshold) {
      const dir = accum < 0 ? 1 : -1;
      accum = 0;
      const prev = S.windowZoom;
      const next = stepWindowZoom(dir, { win });
      if (typeof onZoomChange === 'function') onZoomChange(next, prev, dir > 0 ? 'in' : 'out');
    }
    return true;
  };
}

initWindowZoom();

// Cross-module callback registry wired at boot in web/app.js (prevents circular ES module imports).
export const APP = {
  schedule: () => {},
  schedulePassive: () => {},
  rerender: () => {},
  go: () => {},
  openSession: () => {},
  setFocusMode: () => {},
  toggleFocusMode: () => {},
  openDrawer: () => {},
  closeDrawer: () => {},
  openSpawnModal: () => {},
  openSettingsModal: () => {},
  onWindowZoomChanged: () => {},
  openRenameHostModal: () => {},
  openBackupModal: () => {},
  openMigrateSessionModal: () => {},
  closeModal: () => {},
  notifyOutputUpdated: () => {},
  updateOutputClock: () => {},
  patchTelemetryStrip: () => {},
  compactAgyDb: async () => {},
  compactTranscript: () => {},
  collectUserPrompts: () => [],
  collectSessionLinkedDocs: () => ({ docs: [], sig: '' }),
  jumpToPrompt: () => {},
  scrollToTimelineElement: () => false,
  loadAll: async () => {},
  syncStateSilent: async () => {},
  loadSessionOutput: () => {},
  loadTranscript: async () => {},
  loadEarlierTranscript: async () => {},
  loadAllTranscript: async () => {},
  loadPreview: async () => {},
  loadEarlierPreview: async () => {},
  loadModels: async () => {},
  loadTmuxSessions: async () => {},
  loadSlashCommands: async () => {},
  loadHandoffs: async () => {},
  loadReviews: async () => {},
  refreshReview: async () => {},
  loadPrecision: async () => {},
  connectSSE: () => {},
  renameHost: async () => {},
  updateSlashFromInput: () => {},
  renderAttachBar: () => {},
  closeSlashMenu: () => {},
  ackSessionError: () => {},
};

let attachSeq = 0;
export const nextAttachId = () => `att-${++attachSeq}`;
export const trReqSeq = new Map();
export const pvReqSeq = new Map();
export const trLimitOf = (sid) => UI.trLimit.get(sid) || TRANSCRIPT_LIMIT;
export const pvModeOf = (pane) => UI.pvLines.get(pane) || PREVIEW_LINES;
export const pvKeyOf = (pane, mode = pvModeOf(pane)) => `${pane}:${mode}`;

export const MAX_CACHED_TRANSCRIPTS = 12;
export const MAX_CACHED_PREVIEWS = 12;
export const MAX_CACHED_LIVE_TAILS = 24;
export const COMPACT_TRANSCRIPT_THRESHOLD = 120;
const OPTIMISTIC_EXPIRE_MS = 45000;
const OPTIMISTIC_SLASH_IDLE_EXPIRE_MS = 6000;
const OPTIMISTIC_RESEND_HINT_MS = 6000;
const LONG_PASTE_CHAR_THRESHOLD = 2400;
const LONG_PASTE_LINE_THRESHOLD = 40;
const HEAVY_PREVIEW_CHAR_LIMIT = 512 * 1024;
const TRUNC_MARKER_RE = /(?:\.{3}|…)?\s*(?:<\s*truncated\b[^>]*>|…\(truncated\))\s*(?:\.{3}|…)?/i;
const TRUNC_MARKER_SPLIT_RE = /(?:\.{3}|…)?\s*(?:<\s*truncated\b[^>]*>|…\(truncated\))\s*(?:\.{3}|…)?/gi;
const PASTE_FILE_POINTER_RE = /(?:^|[\s:：\\/])paste-[a-z0-9_-]+\.md\b/i;
const DISALLOWED_CTRL_RE = /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/;
const LEADING_SLASH_CMD_RE = /^\s*\/[a-z0-9_:-]+(?:\s|$)/i;

export function setLiveTailEntry(sessionId, text, updatedMs = Date.now()) {
  if (!sessionId || typeof text !== 'string') return;
  S.liveTails.delete(sessionId);
  S.liveTails.set(sessionId, { text, hash: hashStr(text), updatedMs });
  const activeSid = UI.selSession;
  while (S.liveTails.size > MAX_CACHED_LIVE_TAILS) {
    let victim = null;
    for (const sid of S.liveTails.keys()) {
      if (sid !== sessionId && sid !== activeSid) { victim = sid; break; }
    }
    if (!victim) break;
    S.liveTails.delete(victim);
  }
}

export function normalizeTurnText(str) {
  return String(str || '').replace(/\r\n?/g, '\n').replace(/\s+/g, ' ').trim();
}

export function isSystemWakePrompt(msgOrText) {
  let raw;
  if (typeof msgOrText === 'string') {
    raw = msgOrText;
  } else {
    if (!msgOrText || msgOrText.role !== 'user') return false;
    raw = msgOrText.text;
  }
  const preview = String(raw || '').replace(/\s+/g, ' ').trim();
  if (!preview) return false;
  if (/^(?:\/[a-z0-9_-]+\s+)?\[starfane handoff H-[A-Z0-9_-]+\]/i.test(preview)) {
    return /\b(?:from|intent|summary):\s/i.test(preview);
  }
  if (/^(?:\/[a-z0-9_-]+\s+)?starfane handoff H-[A-Z0-9_-]+\s+\([^)]*->[^)]*\):/i.test(preview)) {
    return true;
  }
  if (/^(?:\/[a-z0-9_-]+\s+)?starfane:\s*/i.test(preview)) {
    return /\b(?:read_inbox|ack_handoff|submit_review|submit_triage|submit_falsifier_verdict|report_milestone)\b/i.test(preview)
      || /(?:^|\s)(?:新消息（M-|来自\s+\S+\s+的交接（H-|请验收\b|待证伪\b|任务\s+\S+|Stage\s+\S+:)/.test(preview)
      || /^starfane:\s*【[^】]+】/.test(preview);
  }
  return preview.startsWith('[后台任务')
    || preview.startsWith('[Swarm 通知]')
    || /^\[来自 [^\]]+ 消息\]/.test(preview)
    || /^Task id "[a-z0-9_-]+(?:\/task-[0-9]+)?"/i.test(preview)
    || preview.startsWith('Task id "');
}

function isSlashCommandText(raw) {
  return LEADING_SLASH_CMD_RE.test(String(raw || ''));
}

function isTrailingPendingToolsMessage(msg) {
  return Boolean(
    msg
    && msg.role === 'assistant'
    && !String(msg.text || '').trim()
    && !msg.kind
    && Array.isArray(msg.tools)
    && msg.tools.length > 0,
  );
}

/**
 * Compute the committed transcript count excluding any ephemeral trailing synthetic
 * `pending_tools` assistant card (`role === 'assistant', text === '', tools.length > 0`),
 * which backend parsers drop and replace in-place when a queued user prompt is ingested.
 */
function computeTranscriptCommittedBounds(tr) {
  if (!tr || tr.state !== 'ok' || tr.source !== 'transcript') {
    return { committedTotal: 0, pessimisticFloor: 0, maxTsMs: 0 };
  }
  const msgs = Array.isArray(tr.messages) ? tr.messages : [];
  const startSeq = Number.isFinite(tr.startSeq) ? tr.startSeq : 0;
  const endSeq = startSeq + msgs.length;
  const latestTotal = Number.isFinite(tr.latestTotalMessages) ? tr.latestTotalMessages : 0;
  const reportedTotal = Math.max(Number.isFinite(tr.totalMessages) ? tr.totalMessages : 0, endSeq);
  let maxTsMs = 0;
  for (let i = 0; i < msgs.length; i++) {
    const ts = msgs[i]?.ts_ms;
    if (typeof ts === 'number' && Number.isFinite(ts) && ts > maxTsMs) maxTsMs = ts;
  }
  const hasLoadedTail = msgs.length > 0 && endSeq >= Math.max(reportedTotal, latestTotal);
  if (hasLoadedTail) {
    const trailingPending = isTrailingPendingToolsMessage(msgs[msgs.length - 1]) ? 1 : 0;
    const committed = Math.max(0, reportedTotal - trailingPending);
    return { committedTotal: committed, pessimisticFloor: committed, maxTsMs };
  }
  const ceiling = Math.max(reportedTotal, latestTotal);
  const committedLoaded = (msgs.length > 0 && endSeq === reportedTotal && isTrailingPendingToolsMessage(msgs[msgs.length - 1]))
    ? Math.max(0, endSeq - 1)
    : endSeq;
  const anchor = ceiling > committedLoaded ? Math.max(committedLoaded, ceiling - 1) : committedLoaded;
  return { committedTotal: anchor, pessimisticFloor: ceiling, maxTsMs };
}

function stripAttachTokens(norm) {
  return norm.replace(/\[(?:图片|Image|粘贴|Paste)\s+#\d+\]/gi, ' ').replace(/\s+/g, ' ').trim();
}

function isImageAttachment(a) {
  return Boolean(a && (a.kind === 'image' || (!String(a.content || '').trim() && a.path)));
}

function attachmentBasename(a) {
  const raw = String(a?.filename || a?.path || '').trim();
  if (!raw) return '';
  const parts = raw.split(/[\\/]/);
  return parts[parts.length - 1] || '';
}

function canonicalizeImageRefs(str) {
  return String(str || '')
    .replace(/\[(?:图片|Image):\s*[^\]]+\]/gi, ' [图片] ')
    .replace(/\[(?:图片|Image)\s+#\d+\]/gi, ' [图片] ');
}

function expandOptimisticInlineRaw(rawText, atts) {
  const normRaw = String(rawText || '').replace(/\r\n?/g, '\n');
  if (!Array.isArray(atts) || !atts.length) return normRaw.trim();
  const tokenEntries = [];
  for (let i = 0; i < atts.length; i++) {
    const tok = String(atts[i]?.token || '').trim();
    if (tok && normRaw.includes(tok) && !tokenEntries.some((e) => e.tok === tok)) {
      tokenEntries.push({ tok, idx: i });
    }
  }
  if (!tokenEntries.length) return normRaw.trim();
  const anchored = new Array(atts.length).fill(false);
  let expanded = '';
  let cursor = 0;
  while (cursor < normRaw.length) {
    const slice = normRaw.slice(cursor);
    let best = null;
    for (let k = 0; k < tokenEntries.length; k++) {
      const { tok, idx } = tokenEntries[k];
      const pos = slice.indexOf(tok);
      if (pos >= 0 && (!best || pos < best.pos || (pos === best.pos && tok.length > best.len))) {
        best = { pos, len: tok.length, idx };
      }
    }
    if (!best) {
      expanded += slice;
      break;
    }
    expanded += slice.slice(0, best.pos);
    anchored[best.idx] = true;
    cursor += best.pos + best.len;
    const att = atts[best.idx];
    if (isImageAttachment(att)) {
      expanded += '[图片]';
    } else {
      const body = String(att?.content || '').replace(/\r\n?/g, '\n');
      expanded += body ? ` ${body} ` : '';
    }
  }
  let assembled = expanded.trim();
  for (let i = 0; i < atts.length; i++) {
    if (anchored[i]) continue;
    const att = atts[i];
    if (isImageAttachment(att)) {
      assembled = assembled ? `${assembled}\n[图片]` : '[图片]';
    } else {
      const body = String(att?.content || '').replace(/\r\n?/g, '\n').trim();
      if (body) assembled = assembled ? `${assembled}\n\n${body}` : body;
    }
  }
  return assembled;
}

function itemMaySpillToPasteFile(rawText, atts, expandedRaw) {
  if (Array.isArray(atts) && atts.some((a) => a && !isImageAttachment(a) && String(a.content || '').trim())) {
    return true;
  }
  const candidate = String(expandedRaw || rawText || '').replace(/\r\n?/g, '\n').trim();
  if (!candidate) return false;
  let extraPathChars = 0;
  if (Array.isArray(atts)) {
    for (let i = 0; i < atts.length; i++) {
      if (isImageAttachment(atts[i])) extraPathChars += String(atts[i]?.path || '').length + 12;
    }
  }
  return ([...candidate].length + extraPathChars) > LONG_PASTE_CHAR_THRESHOLD
    || candidate.split('\n').length > LONG_PASTE_LINE_THRESHOLD
    || DISALLOWED_CTRL_RE.test(candidate);
}

function segmentsAppearInOrder(target, segments) {
  if (!target || !segments.length) return false;
  if (!target.startsWith(segments[0])) return false;
  let cursor = segments[0].length;
  for (let i = 1; i < segments.length; i++) {
    const pos = target.indexOf(segments[i], cursor);
    if (pos < 0) return false;
    cursor = pos + segments[i].length;
  }
  return true;
}

function matchesTruncatedTranscript(rawMsgNorm, itemNorm, itemCanonical) {
  if (!TRUNC_MARKER_RE.test(rawMsgNorm)) return false;
  const rawSegments = rawMsgNorm.split(TRUNC_MARKER_SPLIT_RE).map((s) => s.trim()).filter(Boolean);
  const totalLen = rawSegments.reduce((sum, s) => sum + s.length, 0);
  if (!rawSegments.length || totalLen < 4) return false;
  if (segmentsAppearInOrder(itemNorm, rawSegments)) return true;
  const canonSegments = rawSegments
    .map((s) => normalizeTurnText(canonicalizeImageRefs(s)))
    .filter(Boolean);
  return canonSegments.length > 0 && segmentsAppearInOrder(itemCanonical, canonSegments);
}

function optimisticMatchesContent(item, msg) {
  if (!item || !msg || msg.role !== 'user') return false;
  if (isSystemWakePrompt(msg)) return false;
  const rawMsgNorm = normalizeTurnText(msg.text);
  if (!rawMsgNorm) return false;

  const itemRaw = String(item.text || '');
  const itemNorm = normalizeTurnText(itemRaw);
  const atts = Array.isArray(item.attachments) ? item.attachments : [];
  const imageAtts = atts.filter(isImageAttachment);
  const textAtts = atts.filter((a) => a && !isImageAttachment(a) && String(a.content || '').trim());

  if (itemNorm && rawMsgNorm === itemNorm) return true;

  const expandedRaw = expandOptimisticInlineRaw(itemRaw, atts);
  const itemCanonical = normalizeTurnText(canonicalizeImageRefs(expandedRaw));
  const msgCanonical = normalizeTurnText(canonicalizeImageRefs(rawMsgNorm));
  if (itemCanonical && msgCanonical === itemCanonical) return true;

  if (matchesTruncatedTranscript(rawMsgNorm, itemNorm, itemCanonical)) {
    return true;
  }

  const mNorm = rawMsgNorm;

  if (itemMaySpillToPasteFile(itemRaw, atts, expandedRaw) && PASTE_FILE_POINTER_RE.test(rawMsgNorm)) {
    return true;
  }

  const plain = stripAttachTokens(itemNorm);
  if (imageAtts.length > 0) {
    for (let i = 0; i < imageAtts.length; i++) {
      const imgPath = String(imageAtts[i]?.path || '').trim();
      if (imgPath && rawMsgNorm.includes(imgPath)) return true;
      const baseName = attachmentBasename(imageAtts[i]);
      if (baseName && rawMsgNorm.includes(baseName)) return true;
    }
    if (!plain) {
      if (mNorm === '[图片]' || mNorm.startsWith('请查看这张图片：') || mNorm.startsWith('请查看以下图片：')) {
        return true;
      }
    } else if (mNorm === plain || mNorm.startsWith(`${plain}（附图片：`)) {
      return true;
    }
  }

  if (textAtts.length > 0) {
    for (let i = 0; i < textAtts.length; i++) {
      const bodyNorm = normalizeTurnText(textAtts[i]?.content);
      if (!bodyNorm) continue;
      if (mNorm === bodyNorm) return true;
      const snippet = bodyNorm.slice(0, 32);
      if (snippet.length >= 8 && mNorm.includes(snippet)) return true;
    }
    if (plain.length >= 2 && mNorm.startsWith(`${plain}（附粘贴内容`)) return true;
  }

  if (itemCanonical.length >= 12 && msgCanonical.includes(itemCanonical)) return true;
  if (msgCanonical.length >= 12 && itemCanonical.includes(msgCanonical)) return true;
  if (atts.length > 0 && plain.length >= 4 && mNorm.includes(plain)) return true;

  return false;
}

function optimisticMatchesTranscriptMessage(item, msg, absSeq, committedTotal) {
  if (!optimisticMatchesContent(item, msg)) return false;
  const anchor = Number.isFinite(item.anchor_total) ? item.anchor_total : 0;
  const pessimisticFloor = Number.isFinite(item.anchor_pessimistic_floor) ? item.anchor_pessimistic_floor : anchor;
  if (absSeq >= pessimisticFloor) return true;
  if (absSeq >= anchor) {
    const ts = msg?.ts_ms;
    if (typeof ts !== 'number' || !Number.isFinite(ts)) return true;
    return ts >= (item.created_ms || 0) - 5000;
  }
  if (committedTotal < anchor && typeof msg?.ts_ms === 'number' && Number.isFinite(msg.ts_ms)) {
    const maxPreTs = Number.isFinite(item.anchor_max_ts) ? item.anchor_max_ts : 0;
    if (msg.ts_ms > maxPreTs && msg.ts_ms >= (item.created_ms || 0) - 2000) {
      return true;
    }
  }
  return false;
}

function optimisticMatchesTerminalMessage(item, tr, msg, idx) {
  if (!tr.pvHash || (item.anchor_pv_hash && tr.pvHash === item.anchor_pv_hash)) return false;
  if (!optimisticMatchesContent(item, msg)) return false;
  const termAnchor = Number.isFinite(item.anchor_term_total) ? item.anchor_term_total : 0;
  const total = tr.messages.length;
  if (total > termAnchor) return idx >= termAnchor;
  if (idx < Math.max(0, total - 2)) return false;
  const prevTrailingUser = String(item.anchor_term_trailing_user || '');
  if (!prevTrailingUser) return true;
  const curNorm = normalizeTurnText(msg.text);
  if (curNorm !== prevTrailingUser) return true;
  return idx >= 1 && tr.messages[idx - 1]?.role === 'user' && normalizeTurnText(tr.messages[idx - 1]?.text) === curNorm;
}

function optimisticIdleExpireMs(item) {
  return isSlashCommandText(item?.text) ? OPTIMISTIC_SLASH_IDLE_EXPIRE_MS : OPTIMISTIC_EXPIRE_MS;
}

function armOptimisticExpiryTimer(sid, item) {
  if (!sid || !item || !item.nonce) return;
  if (item._expireTimer) {
    clearTimeout(item._expireTimer);
    item._expireTimer = 0;
  }
  const expireMs = optimisticIdleExpireMs(item);
  const isSlash = isSlashCommandText(item.text);
  const firstStepMs = isSlash ? expireMs : Math.min(OPTIMISTIC_RESEND_HINT_MS, expireMs);
  const scheduleCheck = (delayMs) => {
    if (!hasOptimisticTurn(sid, item.nonce)) return;
    const timer = setTimeout(() => {
      item._expireTimer = 0;
      if (!hasOptimisticTurn(sid, item.nonce)) return;
      if (S.sessions.get(sid)?.state === 'working') {
        item.idle_since_ms = 0;
        scheduleCheck(firstStepMs);
        return;
      }
      const now = Date.now();
      if (!item.idle_since_ms) item.idle_since_ms = now;
      const idleElapsed = now - item.idle_since_ms;
      if (idleElapsed >= expireMs) {
        if (removeOptimisticTurn(sid, item.nonce)) APP.notifyOutputUpdated(sid);
        return;
      }
      APP.notifyOutputUpdated(sid);
      const nextWait = (!isSlash && idleElapsed < OPTIMISTIC_RESEND_HINT_MS)
        ? Math.max(1000, OPTIMISTIC_RESEND_HINT_MS - idleElapsed)
        : Math.max(1000, expireMs - idleElapsed);
      scheduleCheck(nextWait);
    }, delayMs);
    timer?.unref?.();
    item._expireTimer = timer;
  };
  scheduleCheck(firstStepMs);
}

export function addOptimisticTurn(sid, entry) {
  if (!sid || !entry) return null;
  const now = Number.isFinite(entry.created_ms) ? entry.created_ms : Date.now();
  const nonce = entry.nonce || `opt-${now.toString(36)}-${Math.random().toString(36).slice(2, 7)}`;
  const s = S.sessions.get(sid);
  const isWorking = s?.state === 'working';
  const curTr = S.transcripts.get(sid);
  const bounds = computeTranscriptCommittedBounds(curTr);
  const explicitAnchor = Number.isFinite(entry.anchor_total);
  const normalized = {
    ...entry,
    nonce,
    text: String(entry.text ?? ''),
    created_ms: now,
    sent_while_working: entry.sent_while_working !== undefined ? Boolean(entry.sent_while_working) : isWorking,
    idle_since_ms: entry.idle_since_ms !== undefined ? entry.idle_since_ms : (isWorking ? 0 : now),
    anchor_total: explicitAnchor ? entry.anchor_total : bounds.committedTotal,
    anchor_pessimistic_floor: Number.isFinite(entry.anchor_pessimistic_floor)
      ? entry.anchor_pessimistic_floor
      : (explicitAnchor ? entry.anchor_total : bounds.pessimisticFloor),
    anchor_max_ts: Number.isFinite(entry.anchor_max_ts) ? entry.anchor_max_ts : bounds.maxTsMs,
    status: entry.status || 'sending',
    attachments: Array.isArray(entry.attachments) ? entry.attachments : [],
    _expireTimer: entry._expireTimer || 0,
  };
  if (curTr?.autoPollPaused) {
    compactTranscriptEntry(sid);
    APP.loadTranscript(sid, { silent: true });
  }
  const list = UI.optimisticTurns.get(sid) || [];
  list.push(normalized);
  UI.optimisticTurns.set(sid, list);
  return normalized;
}

export function updateOptimisticTurnStatus(sid, nonce, status) {
  if (!sid || !nonce) return false;
  const list = UI.optimisticTurns.get(sid);
  if (!list || !list.length) return false;
  const item = list.find((x) => x.nonce === nonce);
  if (!item) return false;
  const changed = item.status !== status;
  item.status = status;
  if (status === 'sent') {
    item.idle_since_ms = S.sessions.get(sid)?.state === 'working' ? 0 : Date.now();
    armOptimisticExpiryTimer(sid, item);
  } else if (item._expireTimer) {
    clearTimeout(item._expireTimer);
    item._expireTimer = 0;
  }
  return changed;
}

export function removeOptimisticTurn(sid, nonce) {
  if (!sid || !nonce) return null;
  const list = UI.optimisticTurns.get(sid);
  if (!list || !list.length) return null;
  const idx = list.findIndex((x) => x.nonce === nonce);
  if (idx < 0) return null;
  const [removed] = list.splice(idx, 1);
  if (removed?._expireTimer) {
    clearTimeout(removed._expireTimer);
    removed._expireTimer = 0;
  }
  if (!list.length) UI.optimisticTurns.delete(sid);
  return removed;
}

export function hasOptimisticTurn(sid, nonce) {
  const list = sid ? UI.optimisticTurns.get(sid) : null;
  if (!list || !list.length) return false;
  return nonce ? list.some((x) => x.nonce === nonce) : true;
}

export function reconcileOptimisticTurns(sid, tr = S.transcripts.get(sid)) {
  if (!sid) return false;
  const list = UI.optimisticTurns.get(sid);
  if (!list || !list.length) return false;
  const now = Date.now();
  const isWorking = S.sessions.get(sid)?.state === 'working';
  const isTranscript = tr?.state === 'ok' && tr.source === 'transcript' && Array.isArray(tr.messages) && tr.messages.length > 0;
  const isTerminal = !isTranscript && tr?.state === 'ok' && tr.source === 'terminal' && Array.isArray(tr.messages) && tr.messages.length > 0;
  const hasMsgs = isTranscript || isTerminal;
  const startSeq = isTranscript && Number.isFinite(tr.startSeq) ? tr.startSeq : 0;
  const committedTotal = isTranscript ? computeTranscriptCommittedBounds(tr).committedTotal : 0;
  const consumedSeqs = new Set();
  const kept = [];
  let changed = false;

  for (let i = 0; i < list.length; i++) {
    const item = list[i];
    if (item.status === 'sending') {
      // Never reconcile/drop an in-flight optimistic turn before POST /api/dispatch settles;
      // otherwise a subsequent HTTP failure cannot match/rollback cleanly.
      kept.push(item);
      continue;
    }
    const expireMs = optimisticIdleExpireMs(item);
    if (item.status === 'sent') {
      if (isWorking) {
        if (item.idle_since_ms) {
          item.idle_since_ms = 0;
          changed = true;
        }
      } else {
        if (!item.idle_since_ms) {
          item.idle_since_ms = now;
          changed = true;
        }
        if ((now - item.idle_since_ms) >= expireMs) {
          if (item._expireTimer) { clearTimeout(item._expireTimer); item._expireTimer = 0; }
          changed = true;
          continue;
        }
      }
    }
    let matchedSeq = -1;
    if (hasMsgs) {
      for (let j = 0; j < tr.messages.length; j++) {
        const absSeq = startSeq + j;
        if (consumedSeqs.has(absSeq)) continue;
        const ok = isTranscript
          ? optimisticMatchesTranscriptMessage(item, tr.messages[j], absSeq, committedTotal)
          : optimisticMatchesTerminalMessage(item, tr, tr.messages[j], j);
        if (ok) {
          consumedSeqs.add(absSeq);
          matchedSeq = absSeq;
          break;
        }
      }
      if (matchedSeq < 0 && isTranscript && item.status === 'sent' && !item.sent_while_working && isSlashCommandText(item.text)) {
        const anchor = Number.isFinite(item.anchor_total) ? item.anchor_total : 0;
        for (let j = 0; j < tr.messages.length; j++) {
          const absSeq = startSeq + j;
          if (absSeq < anchor) continue;
          const m = tr.messages[j];
          if (isTrailingPendingToolsMessage(m) || isSystemWakePrompt(m)) continue;
          if (typeof m?.ts_ms === 'number' && Number.isFinite(m.ts_ms) && m.ts_ms >= (item.created_ms || 0) - 1000) {
            matchedSeq = absSeq;
            break;
          }
        }
      }
    }
    if (matchedSeq >= 0) {
      if (item._expireTimer) { clearTimeout(item._expireTimer); item._expireTimer = 0; }
      if (isTranscript) {
        const nextFloor = matchedSeq + 1;
        for (let k = i + 1; k < list.length; k++) {
          const later = list[k];
          if (later) {
            later.anchor_total = Math.max(Number.isFinite(later.anchor_total) ? later.anchor_total : 0, nextFloor);
            later.anchor_pessimistic_floor = Math.max(
              Number.isFinite(later.anchor_pessimistic_floor) ? later.anchor_pessimistic_floor : 0,
              nextFloor,
            );
          }
        }
      } else if (isTerminal) {
        const nextTermFloor = matchedSeq + 1;
        for (let k = i + 1; k < list.length; k++) {
          const later = list[k];
          if (later) {
            later.anchor_term_total = Math.max(Number.isFinite(later.anchor_term_total) ? later.anchor_term_total : 0, nextTermFloor);
          }
        }
      }
      changed = true;
      continue;
    }
    kept.push(item);
  }
  if (changed) {
    if (kept.length) UI.optimisticTurns.set(sid, kept);
    else UI.optimisticTurns.delete(sid);
  }
  return changed;
}

export function hashStr(str) {
  let h = 2166136261;
  const s = String(str || '');
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return (h >>> 0).toString(36);
}

/**
 * Memoized per-message content hash stored as a non-enumerable `_h` property so repeated
 * tail polls, "Load earlier" merges, and incremental DOM card reconciliation avoid re-hashing
 * megabytes of unchanged messages.
 */
export function hashMessage(msg) {
  if (!msg) return '0';
  if (typeof msg._h === 'string' && msg._h) return msg._h;
  const tools = Array.isArray(msg.tools) && msg.tools.length ? msg.tools.join(',') : '';
  const txt = String(msg.text || '');
  const thought = String(msg.thought || '');
  const h = hashStr(`${msg.role || ''}|${msg.kind || ''}|${msg.ts_ms || 0}|${msg.delegation || ''}|${tools}|${thought.length}|${thought}|${txt.length}|${txt}`);
  try {
    Object.defineProperty(msg, '_h', { value: h, configurable: true, enumerable: false });
  } catch {
    msg._h = h;
  }
  return h;
}

export function hashTranscriptPayload(source, startSeq, totalMessages, hasMore, msgs) {
  let acc = 2166136261;
  const feed = (s) => {
    for (let i = 0; i < s.length; i++) {
      acc ^= s.charCodeAt(i);
      acc = Math.imul(acc, 16777619);
    }
  };
  feed(`${source}|${startSeq}|${totalMessages}|${hasMore ? 1 : 0}|${msgs.length}`);
  for (let i = 0; i < msgs.length; i++) {
    feed('|');
    feed(hashMessage(msgs[i]));
  }
  return (acc >>> 0).toString(36);
}

/**
 * Compact a loaded transcript back to the default trailing `TRANSCRIPT_LIMIT` window
 * so full-history views don't permanently retain thousands of messages in RAM.
 */
export function compactTranscriptEntry(sessionId) {
  if (!sessionId) return false;
  const tr = S.transcripts.get(sessionId);
  UI.trLimit.delete(sessionId);
  if (!tr || tr.state !== 'ok' || tr.source !== 'transcript') return false;
  if (tr.messages.length <= TRANSCRIPT_LIMIT && !tr.explicitAll && !tr.autoPollPaused) return false;
  const tail = tr.messages.length > TRANSCRIPT_LIMIT ? tr.messages.slice(-TRANSCRIPT_LIMIT) : tr.messages;
  const dropped = tr.messages.length - tail.length;
  const nextStartSeq = (Number.isFinite(tr.startSeq) ? tr.startSeq : 0) + dropped;
  const nextHasMore = nextStartSeq > 0;
  const totalMessages = Math.max(tr.totalMessages || 0, nextStartSeq + tail.length);
  const nextHash = hashTranscriptPayload(tr.source, nextStartSeq, totalMessages, nextHasMore, tail);
  S.transcripts.delete(sessionId);
  S.transcripts.set(sessionId, {
    ...tr,
    messages: tail,
    startSeq: nextStartSeq,
    totalMessages,
    hasMore: nextHasMore,
    nextBefore: nextHasMore ? nextStartSeq : null,
    explicitAll: false,
    loadedAll: !nextHasMore,
    autoPollPaused: false,
    latestTotalMessages: null,
    limit: TRANSCRIPT_LIMIT,
    hash: nextHash,
  });
  return true;
}

/**
 * Insert/update a transcript cache entry with MRU ordering, bounded LRU capacity,
 * and automatic compaction of inactive oversized histories.
 */
export function setTranscriptEntry(sessionId, entry) {
  if (!sessionId) return;
  S.transcripts.delete(sessionId);
  S.transcripts.set(sessionId, entry);
  const activeSid = UI.selSession;
  // Compact any inactive heavy entries first so RAM stays bounded even before eviction.
  for (const [sid, tr] of S.transcripts.entries()) {
    if (sid === sessionId || sid === activeSid) continue;
    if (tr?.state === 'ok' && (tr.messages?.length > COMPACT_TRANSCRIPT_THRESHOLD || tr.explicitAll)) {
      compactTranscriptEntry(sid);
    }
  }
  while (S.transcripts.size > MAX_CACHED_TRANSCRIPTS) {
    let victim = null;
    for (const sid of S.transcripts.keys()) {
      if (sid !== sessionId && sid !== activeSid) { victim = sid; break; }
    }
    if (!victim) break;
    S.transcripts.delete(victim);
    UI.trLimit.delete(victim);
  }
}

/**
 * Insert/update a terminal preview entry with MRU ordering, bounded LRU capacity,
 * and immediate reclamation of inactive `all` / >512 KiB scrollback buffers.
 */
export function setPreviewEntry(key, entry) {
  if (!key) return;
  S.previews.delete(key);
  S.previews.set(key, entry);
  const cur = UI.selSession ? S.sessions.get(UI.selSession) : null;
  const activeKey = cur?.pane ? pvKeyOf(cur.pane) : null;
  const drawerKey = UI.drawer?.kind === 'terminal' && UI.drawer.pane
    ? pvKeyOf(UI.drawer.pane, UI.drawerPvLines)
    : null;
  for (const [k, pv] of [...S.previews.entries()]) {
    if (k === key || k === activeKey || k === drawerKey) continue;
    if (k.endsWith(':all') || pv?.paginated || (pv?.text?.length || 0) > HEAVY_PREVIEW_CHAR_LIMIT) {
      S.previews.delete(k);
    }
  }
  while (S.previews.size > MAX_CACHED_PREVIEWS) {
    let victim = null;
    for (const k of S.previews.keys()) {
      if (k !== key && k !== activeKey && k !== drawerKey) { victim = k; break; }
    }
    if (!victim) break;
    S.previews.delete(victim);
  }
}

/**
 * Release heavy transcript (>120 messages or `all`) and heavy terminal preview (`all` / >512 KiB)
 * buffers when the user switches away from a session so one full-history window never bloats RAM.
 */
export function onLeaveSession(prevSid, nextSid) {
  if (!prevSid || prevSid === nextSid) return;
  const prevTr = S.transcripts.get(prevSid);
  if (prevTr && (prevTr.messages?.length > COMPACT_TRANSCRIPT_THRESHOLD || prevTr.explicitAll)) {
    compactTranscriptEntry(prevSid);
  }
  const prevSess = S.sessions.get(prevSid);
  const pane = prevSess?.pane;
  if (!pane) return;
  const drawerPane = UI.drawer?.kind === 'terminal' ? UI.drawer.pane : null;
  if (drawerPane === pane) return;
  const mode = UI.pvLines.get(pane);
  if (mode === 'all') {
    UI.pvLines.delete(pane);
    S.previews.delete(pvKeyOf(pane, 'all'));
  }
  const curKey = pvKeyOf(pane, mode || PREVIEW_LINES);
  const pv = S.previews.get(curKey);
  if (pv && (pv.paginated || (pv.text?.length || 0) > HEAVY_PREVIEW_CHAR_LIMIT)) {
    S.previews.delete(curKey);
  }
}

export const enc = encodeURIComponent;
export const draft = (key, def = '') => (UI.drafts.has(key) ? UI.drafts.get(key) : def);
export const base = (p) => (p ? String(p).replace(/\/+$/, '').split('/').pop() || p : '—');
export const stateText = (s) => stateLabel(s);
export const stageName = (k) => stageLabel(k);
export const groupDisplayName = (g) => (g === NON_TMUX_GROUP ? L('非 tmux / 后台', 'Non-tmux / Background') : g);
export const short = (s, n = 8) => (s ? String(s).slice(0, n) : '—');

export const RTT_FAST_MAX_MS = 100;
export const RTT_MEDIUM_MAX_MS = 300;
const EPOCH_MS_THRESHOLD = 1_000_000_000_000;

export function hostOf(s) {
  return (s?.host_id && String(s.host_id).trim()) || 'local';
}

export function isRemoteHost(hostId) {
  const id = (hostId && String(hostId).trim()) || 'local';
  return id !== 'local';
}

export function hostRecord(hostId) {
  const id = (hostId && String(hostId).trim()) || 'local';
  return S.hosts.get(id) || null;
}

export function sortedHosts() {
  const list = [...S.hosts.values()].filter((h) => h && h.id);
  if (!list.length) {
    return [{ id: 'local', display_name: L('当前主机', 'This Host'), kind: 'local', status: 'online' }];
  }
  return list.sort((a, b) => {
    if (a.id === 'local') return -1;
    if (b.id === 'local') return 1;
    return a.id.localeCompare(b.id);
  });
}

export function hostStatusLabel(status) {
  return {
    online: L('在线', 'Online'),
    degraded: L('连接降级', 'Degraded'),
    offline: L('已离线', 'Offline'),
  }[status] || String(status || '');
}

export function rttTone(ms) {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return 'fast';
  if (ms <= RTT_FAST_MAX_MS) return 'fast';
  if (ms <= RTT_MEDIUM_MAX_MS) return 'med';
  return 'slow';
}

export function fmtRtt(ms) {
  if (typeof ms !== 'number' || !Number.isFinite(ms) || ms < 0) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

export function isLoopbackHostname(hostname = globalThis.location?.hostname) {
  const h = String(hostname || '').trim().toLowerCase().replace(/^\[|\]$/g, '');
  if (!h || h === 'localhost' || h === '0.0.0.0' || h === '::1') return true;
  return /^127\.\d+\.\d+\.\d+$/.test(h);
}

export function isRemoteWebClient(hostname = globalThis.location?.hostname) {
  return !isLoopbackHostname(hostname);
}

export function recordHubRttSample(sampleMs) {
  if (typeof sampleMs !== 'number' || !Number.isFinite(sampleMs) || sampleMs < 0 || sampleMs > 60_000) {
    return false;
  }
  const clean = Math.max(0, Math.round(sampleMs));
  const prev = S.hubRttMs;
  if (S.hubRttSamples <= 0 || typeof prev !== 'number' || !Number.isFinite(prev)) {
    S.hubRttMs = clean;
  } else {
    S.hubRttMs = Math.round(prev * 0.65 + clean * 0.35);
  }
  S.hubRttSamples += 1;
  return S.hubRttMs !== prev;
}

export function hostLatencyInfo(hostId, hostRec = null, opts = {}) {
  const id = (hostId && String(hostId).trim()) || 'local';
  const rec = hostRec || S.hosts.get(id) || null;
  const remoteClient = opts.remoteClient !== undefined ? Boolean(opts.remoteClient) : isRemoteWebClient();
  const rawHub = opts.hubRttMs !== undefined ? opts.hubRttMs : S.hubRttMs;
  const hubRtt = typeof rawHub === 'number' && Number.isFinite(rawHub) && rawHub >= 0 && rawHub <= 60_000
    ? Math.round(rawHub)
    : null;
  const hopRtt = typeof rec?.rtt_ms === 'number' && Number.isFinite(rec.rtt_ms) && rec.rtt_ms >= 0
    ? Math.round(rec.rtt_ms)
    : null;
  const syncMs = typeof rec?.sync_ms === 'number' && Number.isFinite(rec.sync_ms) && rec.sync_ms >= 0
    ? Math.round(rec.sync_ms)
    : null;
  const conn = opts.conn !== undefined ? opts.conn : S.conn;
  const hubName = hostDisplayName('local');
  const nodeName = hostDisplayName(id);

  if (id === 'local') {
    if (!remoteClient || hubRtt == null || conn === 'down') {
      return { show: false, rttMs: null, hubRttMs: hubRtt, hopRttMs: null, syncMs: null, isEndToEnd: false, title: '' };
    }
    return {
      show: true,
      rttMs: hubRtt,
      hubRttMs: hubRtt,
      hopRttMs: null,
      syncMs: null,
      isEndToEnd: false,
      title: L(
        `当前设备 → ${hubName} 往返延迟 ${fmtRtt(hubRtt)}`,
        `Client → ${hubName} RTT ${fmtRtt(hubRtt)}`,
      ),
    };
  }

  if (rec?.status === 'offline' || hopRtt == null) {
    return { show: false, rttMs: null, hubRttMs: hubRtt, hopRttMs: hopRtt, syncMs, isEndToEnd: false, title: '' };
  }

  const syncSuffix = syncMs != null
    ? L(` · 同步耗时 ${fmtRtt(syncMs)}`, ` · Sync ${fmtRtt(syncMs)}`)
    : '';
  if (remoteClient && hubRtt != null) {
    const total = hubRtt + hopRtt;
    return {
      show: true,
      rttMs: total,
      hubRttMs: hubRtt,
      hopRttMs: hopRtt,
      syncMs,
      isEndToEnd: true,
      title: L(
        `端到端往返延迟约 ${fmtRtt(total)}（当前设备 → ${hubName} ${fmtRtt(hubRtt)} + ${hubName} → ${nodeName} ${fmtRtt(hopRtt)}）${syncSuffix}`,
        `End-to-end RTT ~${fmtRtt(total)} (Client → ${hubName} ${fmtRtt(hubRtt)} + ${hubName} → ${nodeName} ${fmtRtt(hopRtt)})${syncSuffix}`,
      ),
    };
  }
  if (remoteClient) {
    return {
      show: true,
      rttMs: hopRtt,
      hubRttMs: null,
      hopRttMs: hopRtt,
      syncMs,
      isEndToEnd: false,
      title: L(
        `${hubName} → ${nodeName} ${fmtRtt(hopRtt)}（当前设备延迟测量中…）${syncSuffix}`,
        `${hubName} → ${nodeName} ${fmtRtt(hopRtt)} (measuring client RTT…)${syncSuffix}`,
      ),
    };
  }
  return {
    show: true,
    rttMs: hopRtt,
    hubRttMs: null,
    hopRttMs: hopRtt,
    syncMs,
    isEndToEnd: false,
    title: L(
      `${hubName} → ${nodeName} 往返延迟 ${fmtRtt(hopRtt)}${syncSuffix}`,
      `${hubName} → ${nodeName} RTT ${fmtRtt(hopRtt)}${syncSuffix}`,
    ),
  };
}

export function formatRetryCountdown(nextRetryMs) {
  if (typeof nextRetryMs !== 'number' || !Number.isFinite(nextRetryMs) || nextRetryMs <= 0) return '';
  const remMs = nextRetryMs > EPOCH_MS_THRESHOLD
    ? Math.max(0, nextRetryMs - Date.now())
    : nextRetryMs;
  if (remMs <= 0) return '';
  const secs = Math.ceil(remMs / 1000);
  return L(`${secs}s 后重试`, `retry in ${secs}s`);
}

export function hostDisplayName(hostId, fallbackSession = null) {
  const id = (hostId && String(hostId).trim()) || 'local';
  const rec = S.hosts.get(id);
  if (rec?.display_name && !/^local$/i.test(rec.display_name.trim())) return rec.display_name;
  if (fallbackSession?.host_display_name && !/^local$/i.test(fallbackSession.host_display_name.trim())) {
    return fallbackSession.host_display_name;
  }
  return id === 'local' ? L('当前主机', 'This Host') : id;
}

export function shortPaneId(s) {
  if (!s?.pane) return '';
  const raw = String(s.pane);
  const hid = hostOf(s);
  if (hid !== 'local' && raw.startsWith(`${hid}:`)) return raw.slice(hid.length + 1);
  return raw;
}

export function paneDisplayId(s) {
  const raw = shortPaneId(s);
  if (!raw) return '';
  const name = hostDisplayName(hostOf(s), s);
  return name ? `${name}:${raw}` : raw;
}

export function muxKindOf(s) {
  if (s?.mux_kind) return s.mux_kind;
  const p = String(s?.pane || '');
  if (p.startsWith('zj:') || p.includes(':zj:')) return 'zellij';
  return 'tmux';
}

export function isTmuxSession(s) {
  const hasPane = Boolean(s?.pane && String(s.pane).trim());
  if (s?.state !== 'ended') return hasPane;
  return hasPane || Boolean(s?.tmux_target && String(s.tmux_target).trim());
}

function stripHostPrefixFromMux(val, hostId) {
  const str = String(val || '').trim();
  const hid = hostId ? String(hostId).trim() : '';
  return hid && hid !== 'local' && str.startsWith(`${hid}:`) ? str.slice(hid.length + 1).trim() : str;
}

function rawTmuxGroupOfActive(s) {
  if (s.tmux_target && String(s.tmux_target).includes(':')) {
    const raw = String(s.tmux_target);
    if (raw.startsWith('zj:')) return raw.slice(3).split('/')[0] || 'zellij';
    return raw.split(':')[0];
  }
  if (s.tmux_target && String(s.tmux_target).trim()) return String(s.tmux_target).trim();
  if (s.pane && String(s.pane).trim()) {
    if (s.tmux_label && String(s.tmux_label).includes('-')) return String(s.tmux_label).split('-')[0];
    return muxKindOf(s) === 'zellij' ? 'zellij' : 'tmux';
  }
  return NON_TMUX_GROUP;
}

export function tmuxGroupOf(s) {
  const hasPane = Boolean(s?.pane && String(s.pane).trim());
  if (s?.state !== 'ended' && !hasPane) {
    if (s?.agent === 'dsh' && s?.discovered_only && !s?.tmux_target && !s?.rollover_to) {
      return NON_TMUX_GROUP;
    }
    if (s?.state === 'suspended' && s?.tmux_label && String(s.tmux_label).trim()) {
      const hid = s.host_id ? String(s.host_id).trim() : 'local';
      const rawLabel = String(s.tmux_label).trim();
      const hasHostPfx = Boolean(hid && hid !== 'local' && rawLabel.startsWith(`${hid}:`));
      const cleanLabel = stripHostPrefixFromMux(rawLabel, hid);
      if (cleanLabel) {
        let bestRaw = '';
        let bestBaseLen = -1;
        let hostUsesPrefix = false;
        for (const other of S.sessions.values()) {
          if (!other || other === s || other.is_subagent || other.state === 'ended') continue;
          if (!String(other.pane || '').trim()) continue;
          const ohid = other.host_id ? String(other.host_id).trim() : 'local';
          if (ohid !== hid) continue;
          const og = rawTmuxGroupOfActive(other);
          if (!og || og === NON_TMUX_GROUP) continue;
          if (hid !== 'local' && og.startsWith(`${hid}:`)) hostUsesPrefix = true;
          const ogBase = stripHostPrefixFromMux(og, hid);
          if (!ogBase) continue;
          if ((cleanLabel === ogBase || cleanLabel.startsWith(`${ogBase}-`)) && ogBase.length > bestBaseLen) {
            bestBaseLen = ogBase.length;
            bestRaw = og;
          }
        }
        if (bestRaw) return bestRaw;
        const fallbackPrefix = cleanLabel.includes('-') ? cleanLabel.split('-')[0] : cleanLabel;
        if (fallbackPrefix) {
          return (hostUsesPrefix || hasHostPfx) && hid !== 'local'
            ? `${hid}:${fallbackPrefix}`
            : fallbackPrefix;
        }
      }
    }
    return NON_TMUX_GROUP;
  }
  return rawTmuxGroupOfActive(s);
}

export function modelBaseOf(model, effort) {
  if (!model) return '';
  if (effort && model.toLowerCase().endsWith(`-${effort.toLowerCase()}`)) {
    return model.slice(0, -(effort.length + 1));
  }
  return model;
}

export function modelEffortLabel(model, effort) {
  const m = modelBaseOf(model, effort);
  if (m && effort) return `${m} · ${effort}`;
  return m || effort || '';
}

export function isAgyOrchestratorModel(modelId) {
  return String(modelId || '').toLowerCase().includes('orchestrator');
}

export function normalizeAgyModelIdClient(raw) {
  const s = String(raw || '').trim();
  const low = s.toLowerCase();
  if (!low) return '';
  if (low === 'orchestrator (neon)' || low === 'orchestrator(neon)') return 'gemini-pro-orchestrator-neon';
  if (low === 'orchestrator (carbon)' || low === 'orchestrator(carbon)') return 'gemini-pro-orchestrator';
  if (low === 'orchestrator (argon)' || low === 'orchestrator(argon)') return 'gemini-pro-orchestrator-argon';
  if (low === 'orchestrator' || low.startsWith('orchestrator ·')) {
    if (low.includes('argon')) return 'gemini-pro-orchestrator-argon';
    if (low.includes('carbon')) return 'gemini-pro-orchestrator';
    return 'gemini-pro-orchestrator-neon';
  }
  return s;
}

export function agyOrchestratorVariantName(modelId) {
  const low = String(modelId || '').toLowerCase();
  if (low.includes('neon')) return 'Neon';
  if (low.includes('argon')) return 'Argon';
  if (low.includes('carbon') || low === 'gemini-pro-orchestrator') return 'Carbon';
  return 'Orch';
}

export function shortAgyModelTag(modelId, effort = '') {
  const raw = modelBaseOf(String(modelId || '').trim(), effort);
  const low = raw.toLowerCase();
  let shortName = raw;
  if (low === 'gemini-4-neon') shortName = 'Neon';
  else if (low === 'gemini-helium' || low === 'gemini-4-helium') shortName = 'Helium';
  else if (low === 'gemini-4-hydrogen') shortName = 'Hydrogen';
  else if (low === 'gemini-4-carbon') shortName = 'Carbon';
  else if (low === 'gemini-4-argon') shortName = 'Argon';
  else if (low === 'gemini-3.8-flash') shortName = '3.8 Flash';
  else if (low === 'claude-opus-5-5' || low === 'claude-opus-5.5') shortName = 'Opus 5.5';
  else if (low === 'claude-sonnet-5-5' || low === 'claude-sonnet-5.5') shortName = 'Sonnet 5.5';
  else if (low === 'gpt-oss-120b') shortName = 'GPT-OSS';
  const eff = String(effort || '').trim();
  return eff && eff !== 'fixed' ? `${shortName}·${eff}` : shortName;
}

export function canSwitchSessionModel(s) {
  return Boolean(s && !s.is_subagent && s.agent !== 'shell' && s.state !== 'ended');
}

export function matchDshCatalogModel(mInfo, rawModel) {
  const q = String(rawModel || '').trim().toLowerCase();
  if (!q || !mInfo || !Array.isArray(mInfo.models)) return null;
  const stripBadge = (lbl) => String(lbl || '').replace(/\s+\([^)]+\)\s*$/, '').trim().toLowerCase();
  const qBase = stripBadge(q);
  return mInfo.models.find((m) => {
    const id = String(m?.id || '').trim().toLowerCase();
    const lbl = String(m?.label || '').trim().toLowerCase();
    const baseLbl = stripBadge(lbl);
    return id === q || lbl === q || (baseLbl && (baseLbl === q || baseLbl === qBase));
  }) || null;
}

export function sessionModelDisplay(s) {
  if (!s) return { label: '', tooltip: '' };
  if (s.agent === 'agy' && !s.custom_agent && isAgyOrchestratorModel(s.model)) {
    const v = agyOrchestratorVariantName(s.model);
    const orch = s.agy_orchestrator;
    if (orch?.planner_model && orch?.executor_model) {
      const pShort = shortAgyModelTag(orch.planner_model, orch.planner_effort);
      const eShort = shortAgyModelTag(orch.executor_model, orch.executor_effort);
      const pFull = orch.planner_label || pShort;
      const eFull = orch.executor_label || eShort;
      return {
        label: `Orch (${v}) · ${pShort}→${eShort}`,
        tooltip: `Orchestrator (${v})\nPlanner (${L('思考', 'Plan')}): ${pFull}\nExecutor (${L('执行', 'Exec')}): ${eFull}`,
      };
    }
    const baseLbl = modelEffortLabel(s.model, s.effort) || `Orchestrator (${v})`;
    return { label: baseLbl, tooltip: baseLbl };
  }
  let modelName = s.model;
  if (s.agent === 'dsh' && !s.custom_agent && modelName) {
    const matched = matchDshCatalogModel(modelsForAgent('dsh', hostOf(s)), modelName);
    if (matched?.label) modelName = matched.label;
  }
  let baseLbl = modelEffortLabel(modelName, s.effort);
  if (s.agent === 'codex' && s.service_tier && s.service_tier !== 'default') {
    const tierTag = s.service_tier === 'ultrafast' ? 'Ultrafast' : 'Fast';
    baseLbl = baseLbl ? `${baseLbl} · ${tierTag}` : tierTag;
  }
  return { label: baseLbl, tooltip: baseLbl };
}

export function sessionLabel(s) {
  if (s.tmux_label) return s.tmux_label;
  if (s.tmux_target) return s.tmux_target;
  return `${sessionAgentId(s)} ${s.pane || base(s.git_root || s.cwd)}`.trim();
}

export function sessionWindowTitle(s) {
  if (!s) return '';
  if (s.is_subagent) return subagentDisplayName(s);
  const hid = s.host_id ? String(s.host_id).trim() : '';
  const stripHost = (v) => {
    const str = String(v || '').trim();
    return hid && hid !== 'local' && str.startsWith(`${hid}:`) ? str.slice(hid.length + 1).trim() : str;
  };
  const cleanLabel = stripHost(s.tmux_label);
  const cleanTarget = stripHost(s.tmux_target);
  let muxSession = '';
  if (cleanTarget.startsWith('zj:')) {
    muxSession = cleanTarget.slice(3).split('/')[0] || '';
  } else if (cleanTarget.includes(':')) {
    muxSession = cleanTarget.split(':')[0] || '';
  } else if (cleanLabel.startsWith(`${AGENT_AUTO_TMUX_SESSION}-`)) {
    muxSession = AGENT_AUTO_TMUX_SESSION;
  } else {
    const g = tmuxGroupOf(s);
    if (g && g !== NON_TMUX_GROUP) muxSession = stripHost(g);
  }
  if (cleanLabel) {
    return muxSession
      ? sidebarWindowTitle({ ...s, tmux_label: cleanLabel, tmux_target: cleanTarget }, muxSession)
      : cleanLabel;
  }
  if (cleanTarget) return cleanTarget;
  return sessionLabel(s);
}

export function sessionHoverFullTitle(s) {
  if (!s) return '';
  const full = (s.is_subagent ? subagentDisplayName(s) : sessionLabel(s)) || '';
  if (!full) return '';
  return /^starfane(?:\b|[-·:\s])/i.test(full) ? full : `starfane · ${full}`;
}

export function sidebarWindowTitle(s, group = '') {
  const raw = String(s?.tmux_label || s?.tmux_target || base(s?.git_root || s?.cwd) || '').trim();
  if (!raw) return '—';
  const g = typeof group === 'string' ? group.trim() : '';
  if (!g || g === NON_TMUX_GROUP) return raw;
  const candidate = raw.startsWith(`zj:${g}/`) || raw.startsWith(`zj:${g}:`) || raw.startsWith(`zj:${g}-`)
    ? raw.slice(3)
    : raw;
  for (const sep of ['-', '/', ':']) {
    const pfx = `${g}${sep}`;
    if (candidate.startsWith(pfx)) {
      const stripped = candidate.slice(pfx.length).trim();
      return stripped || raw;
    }
  }
  return raw;
}

export function sidebarSubMeta(s, group = '') {
  const hasLabelAndTarget = Boolean(s?.tmux_label && s?.tmux_target);
  const raw = hasLabelAndTarget ? String(s.tmux_target).trim() : base(s?.git_root || s?.cwd);
  if (!hasLabelAndTarget || !raw) return raw;
  const g = typeof group === 'string' ? group.trim() : '';
  if (!g || g === NON_TMUX_GROUP) return raw;
  const target = raw.startsWith('zj:') ? raw.slice(3) : raw;
  for (const sep of [':', '/']) {
    const pfx = `${g}${sep}`;
    if (target.startsWith(pfx)) {
      const stripped = target.slice(pfx.length).replace(/^[:/]+/, '').trim();
      return stripped || raw;
    }
  }
  return raw;
}

export function subagentDisplayName(c) {
  if (c.tmux_label) return c.tmux_label;
  const id = String(c.session_id || '');
  if (id.includes('/')) return id.split('/').slice(1).join('/');
  return short(id, 14);
}

export function setMute(until) {
  S.muteUntil = typeof until === 'number' && Number.isFinite(until) && until > 0 ? until : 0;
  try {
    localStorage.setItem('starfane_mute_until', String(S.muteUntil));
  } catch { /* ignore */ }
}

function cleanMuteMs(v) {
  return typeof v === 'number' && Number.isFinite(v) && v > 0 ? v : 0;
}

function normalizeNotifierItem(item, globalUntil, channelMutes) {
  if (typeof item === 'string') {
    const id = item.trim();
    if (!id) return null;
    const chUntil = cleanMuteMs(channelMutes[id]);
    const eff = Math.max(globalUntil || 0, chUntil);
    return {
      id,
      kind: id.startsWith('feishu') ? 'feishu' : 'webhook',
      ownership: 'node_local',
      channel_muted_until_ms: chUntil || null,
      muted_until_ms: eff || null,
    };
  }
  if (!item || typeof item !== 'object') return null;
  const id = String(item.id || '').trim();
  if (!id) return null;
  const chUntil = cleanMuteMs(channelMutes[id] ?? item.channel_muted_until_ms);
  const eff = Math.max(globalUntil || 0, chUntil, cleanMuteMs(item.muted_until_ms));
  return {
    id,
    kind: String(item.kind || 'webhook').toLowerCase(),
    ownership: String(item.ownership || 'node_local'),
    channel_muted_until_ms: chUntil || null,
    muted_until_ms: eff || null,
  };
}

function feishuDiagDiffSig(diag) {
  if (!diag || typeof diag !== 'object') return 'none';
  const consumers = [...(Array.isArray(diag.consumers) ? diag.consumers : [])]
    .sort((a, b) => String(a?.key || '').localeCompare(String(b?.key || '')))
    .map((c) => `${c?.key || ''}|${c?.status || ''}|${c?.event_count || 0}|${c?.restart_count || 0}|${c?.last_heartbeat_ms || 0}|${c?.last_event_ms || 0}|${c?.last_error || ''}`)
    .join(',');
  const events = Array.isArray(diag.recent_events) ? diag.recent_events : [];
  const newestTs = events.reduce((mx, ev) => Math.max(mx, Number(ev?.ts_ms || 0)), 0);
  return `${diag.enabled ? 1 : 0}|${diag.total_sent || 0}|${diag.total_errors || 0}|${diag.avg_latency_ms ?? ''}|${events.length}|${newestTs}|${consumers}`;
}

export function notifiersDiffSig() {
  const chMutes = Object.entries(S.channelMutes || {})
    .filter(([, v]) => cleanMuteMs(v) > 0)
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([k, v]) => `${k}=${v}`)
    .join(',');
  const list = (S.notifiers || [])
    .map((n) => `${n.id}|${n.kind}|${n.ownership}|${n.channel_muted_until_ms || 0}|${n.muted_until_ms || 0}`)
    .join(';');
  return `${S.notifiersLoaded ? 1 : 0}|${S.muteUntil || 0}|${chMutes}|${list}|${feishuDiagDiffSig(S.feishuDiagnostics)}`;
}

export function applyNotifiersSnapshot(payload) {
  if (!payload || typeof payload !== 'object') return false;
  const beforeSig = notifiersDiffSig();

  if (Object.prototype.hasOwnProperty.call(payload, 'feishu_diagnostics')) {
    S.feishuDiagnostics = payload.feishu_diagnostics && typeof payload.feishu_diagnostics === 'object'
      ? payload.feishu_diagnostics
      : null;
  }

  const hasGlobal = Object.prototype.hasOwnProperty.call(payload, 'global_mute_until_ms');
  const hasChannelMutes = payload.channel_mutes && typeof payload.channel_mutes === 'object' && !Array.isArray(payload.channel_mutes);
  const hasDetails = Array.isArray(payload.details);
  const hasNotifiers = Array.isArray(payload.notifiers);

  if (hasGlobal) {
    setMute(cleanMuteMs(payload.global_mute_until_ms));
  } else if (!hasChannelMutes && !hasDetails && Object.prototype.hasOwnProperty.call(payload, 'feishu_muted_until_ms')) {
    setMute(cleanMuteMs(payload.feishu_muted_until_ms));
  }

  if (hasChannelMutes) {
    const nextMutes = {};
    for (const [k, v] of Object.entries(payload.channel_mutes)) {
      const id = String(k || '').trim();
      const ms = cleanMuteMs(v);
      if (id && ms > 0) nextMutes[id] = ms;
    }
    S.channelMutes = nextMutes;
  }

  let rawList = null;
  if (hasDetails) {
    rawList = payload.details;
  } else if (hasNotifiers) {
    // In GET /api/state, `notifiers` is the full detail object array (or [] when 0 configured).
    // In legacy GET /api/notifiers without `details`, `notifiers` may be string[].
    rawList = payload.notifiers;
  }

  if (rawList !== null) {
    if (!hasChannelMutes) {
      const derived = {};
      for (const item of rawList) {
        if (item && typeof item === 'object' && item.id) {
          const ms = cleanMuteMs(item.channel_muted_until_ms);
          if (ms > 0) derived[String(item.id)] = ms;
        }
      }
      S.channelMutes = derived;
    }
    const normalized = rawList
      .map((item) => normalizeNotifierItem(item, S.muteUntil, S.channelMutes))
      .filter(Boolean)
      .sort((a, b) => a.id.localeCompare(b.id));
    S.notifiers = normalized;
    S.notifiersLoaded = true;
  } else if (hasGlobal || hasChannelMutes) {
    // SSE `notifiers` event updates mute timestamps without re-sending the static channel list.
    S.notifiers = (S.notifiers || []).map((n) => {
      const chUntil = cleanMuteMs(S.channelMutes[n.id]);
      const eff = Math.max(S.muteUntil || 0, chUntil);
      return {
        ...n,
        channel_muted_until_ms: chUntil || null,
        muted_until_ms: eff || null,
      };
    });
  }

  if (UI.muteTarget !== 'all' && !S.notifiers.some((n) => n.id === UI.muteTarget)) {
    UI.muteTarget = 'all';
  }

  return notifiersDiffSig() !== beforeSig;
}

export const globalMuted = (now = Date.now()) => S.muteUntil > now;

export function channelMuteUntil(id, now = Date.now()) {
  if (!id) return 0;
  const ms = cleanMuteMs(S.channelMutes?.[id]);
  return ms > now ? ms : 0;
}

export function effectiveMuteUntil(id, now = Date.now()) {
  const g = S.muteUntil > now ? S.muteUntil : 0;
  const c = channelMuteUntil(id, now);
  return Math.max(g, c);
}

export function activeChannelMuteIds(now = Date.now()) {
  const known = S.notifiers.length ? new Set(S.notifiers.map((n) => n.id)) : null;
  const ids = [];
  for (const [id, v] of Object.entries(S.channelMutes || {})) {
    const ms = cleanMuteMs(v);
    if (ms > now && (!known || known.has(id))) ids.push(id);
  }
  ids.sort();
  return ids;
}

export function mutedChannelCount(now = Date.now()) {
  if (globalMuted(now)) return S.notifiers.length;
  return activeChannelMuteIds(now).length;
}

export const anyMuted = (now = Date.now()) => globalMuted(now) || activeChannelMuteIds(now).length > 0;
export const muted = () => anyMuted();

export function notifyTopSig() {
  const now = Date.now();
  const minBucket = (ts) => (isIndefiniteMute(ts) ? 'inf' : (ts > now ? Math.ceil((ts - now) / 60000) : 0));
  const gBucket = minBucket(S.muteUntil);
  const chBuckets = activeChannelMuteIds(now)
    .map((id) => `${id}:${minBucket(channelMuteUntil(id, now))}`)
    .join(',');
  const busyKeys = [...UI.busy]
    .filter((k) => k === 'mute' || k === 'feishu-diag' || k.startsWith('mute:') || k.startsWith('notify-test:'))
    .sort()
    .join(',');
  return `${notifiersDiffSig()}|${gBucket}|${chBuckets}|${UI.muteMenu ? 1 : 0}|${UI.muteTarget}|${busyKeys}`;
}

export const connState = () => (S.restarting ? 'restarting' : (S.healthFails >= 2 ? 'down' : S.conn));

const EMPTY_ARR = Object.freeze([]);
let derivedSessionsCache = null;
let alertCountCache = null;

export function bumpSessionsRev() {
  S.sessionsRev = (S.sessionsRev + 1) | 0;
}

function shallowPlainObjEqual(x, y) {
  if (x === y) return true;
  if (!x || !y || typeof x !== 'object' || typeof y !== 'object') return false;
  if (Array.isArray(x) || Array.isArray(y)) {
    if (!Array.isArray(x) || !Array.isArray(y) || x.length !== y.length) return false;
    for (let i = 0; i < x.length; i++) {
      if (x[i] !== y[i] && JSON.stringify(x[i]) !== JSON.stringify(y[i])) return false;
    }
    return true;
  }
  const ka = Object.keys(x);
  const kb = Object.keys(y);
  if (ka.length !== kb.length) return false;
  for (let i = 0; i < ka.length; i++) {
    const k = ka[i];
    if (x[k] !== y[k]) return false;
  }
  return true;
}

export function sessionRecordEqual(a, b) {
  if (a === b) return true;
  if (!a || !b) return false;
  const ka = Object.keys(a);
  const kb = Object.keys(b);
  if (ka.length !== kb.length) return false;
  for (let i = 0; i < ka.length; i++) {
    const k = ka[i];
    const va = a[k];
    const vb = b[k];
    if (va === vb) continue;
    if (k === 'metrics') {
      if (JSON.stringify(va || null) !== JSON.stringify(vb || null)) return false;
    } else if (va && vb && typeof va === 'object' && typeof vb === 'object') {
      if (!shallowPlainObjEqual(va, vb)) return false;
    } else {
      return false;
    }
  }
  return true;
}

function deriveWindowGroupKey(s) {
  if (!s || !s.tmux_target) return null;
  const raw = String(s.tmux_target).trim();
  if (!raw || raw.startsWith('zj:')) return null;
  const colon = raw.lastIndexOf(':');
  if (colon <= 0) return null;
  const afterColon = raw.slice(colon + 1);
  const dot = afterColon.lastIndexOf('.');
  const winPart = dot > 0 ? afterColon.slice(0, dot) : afterColon;
  if (!winPart) return null;
  return `${hostOf(s)}|${raw.slice(0, colon)}:${winPart}`;
}

function isRolledOverPredecessor(s) {
  return Boolean(s && !s.is_subagent && s.state === 'suspended' && String(s.rollover_to || '').trim());
}

function getDerivedSessions() {
  const rev = S.sessionsRev;
  const showEnded = Boolean(UI.showEnded);
  if (derivedSessionsCache && derivedSessionsCache.rev === rev && derivedSessionsCache.showEnded === showEnded) {
    return derivedSessionsCache;
  }
  const roots = [];
  const subsByParent = new Map();
  const visibleSubagentsByParent = new Map();
  const windowPaneSets = new Map();
  for (const s of S.sessions.values()) {
    if (s.is_subagent) {
      const pid = s.parent_session_id;
      if (pid) {
        let arr = subsByParent.get(pid);
        if (!arr) {
          arr = [];
          subsByParent.set(pid, arr);
        }
        arr.push(s);
        if (showEnded || s.state !== 'ended') {
          let vis = visibleSubagentsByParent.get(pid);
          if (!vis) {
            vis = [];
            visibleSubagentsByParent.set(pid, vis);
          }
          vis.push(s);
        }
      }
    } else if (showEnded || (s.state !== 'ended' && !isRolledOverPredecessor(s))) {
      roots.push(s);
    }
    if (s && !s.is_subagent && String(s.pane || '').trim() && s.state !== 'ended' && !isRolledOverPredecessor(s)) {
      const wk = deriveWindowGroupKey(s);
      if (wk) {
        let set = windowPaneSets.get(wk);
        if (!set) {
          set = new Set();
          windowPaneSets.set(wk, set);
        }
        set.add(String(s.pane).trim());
      }
    }
  }
  const splitWindowKeys = new Set();
  for (const [wk, set] of windowPaneSets.entries()) {
    if (set.size > 1) splitWindowKeys.add(wk);
  }
  roots.sort((a, b) => (STATE_PRIO[a.state] ?? 5) - (STATE_PRIO[b.state] ?? 5) || (b.last_event_ms || 0) - (a.last_event_ms || 0));
  derivedSessionsCache = { rev, showEnded, roots, subsByParent, visibleSubagentsByParent, splitWindowKeys };
  return derivedSessionsCache;
}

export function rootSessions() {
  return getDerivedSessions().roots;
}

export function subagentsOf(parentId) {
  return getDerivedSessions().subsByParent.get(parentId) || EMPTY_ARR;
}

export function visibleSubagentsOf(parentId) {
  return getDerivedSessions().visibleSubagentsByParent.get(parentId) || EMPTY_ARR;
}

export function getSplitWindowKeys() {
  return getDerivedSessions().splitWindowKeys;
}

export function currentSession() {
  if (UI.selSession && S.sessions.has(UI.selSession)) return S.sessions.get(UI.selSession);
  return rootSessions()[0] || null;
}

export const allPipelines = () => [...S.pipelines.values()].sort((a, b) => (b.updated_ms || 0) - (a.updated_ms || 0));
export const isFinished = (p) => ['done', 'cancelled', 'failed'].includes(p.status);
export const stageOf = (p, k) => (p.stages || []).find((s) => s.id === k);

export function activeStage(p) {
  const st = p.stages || [];
  return st.find((s) => ['awaiting_human', 'blocked', 'failed'].includes(s.status))
    || st.find((s) => s.status === 'running')
    || st.find((s) => s.status === 'pending')
    || st[st.length - 1];
}

export const lastArtifact = (st) => (st && st.artifacts && st.artifacts.length ? st.artifacts[st.artifacts.length - 1] : null);

export function inboxItems() {
  const items = [];
  const seen = new Set();
  const add = (kind, o) => {
    const key = `${kind}:${o.pid || o.sid || o.rid || ''}`;
    if (seen.has(key)) return;
    seen.add(key);
    items.push({ key, kind, ...o });
  };
  for (const a of S.attention) {
    const kind = a.kind === 'blocked' && a.session_id ? 'session_alert' : a.kind;
    add(kind, { pid: a.pipeline_id, sid: a.session_id, rid: a.review_id, title: a.title, since: a.since_ms });
  }
  for (const p of S.pipelines.values()) {
    if (p.status === 'awaiting_binding_confirm') add('binding_confirm', { pid: p.id, title: L(`确认绑定：${p.goal}`, `Confirm bindings: ${p.goal}`), since: p.updated_ms });
    const ah = (p.stages || []).find((s) => s.status === 'awaiting_human');
    if (p.status === 'awaiting_human' && ah) {
      if (ah.id === 'plan') add('plan_approval', { pid: p.id, title: L(`批准计划：${p.goal}`, `Approve plan: ${p.goal}`), since: p.updated_ms });
      else if (ah.id === 'triage') add('triage_ready', { pid: p.id, title: L(`快筛结论待决：${p.goal}`, `Triage decision needed: ${p.goal}`), since: p.updated_ms });
      else add('blocked', { pid: p.id, title: L(`${stageName(ah.id)} 需要人工处理：${p.goal}`, `${stageName(ah.id)} needs human action: ${p.goal}`), since: p.updated_ms });
    }
    if (p.status === 'blocked') add('blocked', { pid: p.id, title: L(`流程阻塞：${p.goal}`, `Pipeline blocked: ${p.goal}`), since: p.updated_ms });
  }
  for (const s of S.sessions.values()) {
    if (!s.is_subagent && (isTmuxSession(s) || s.stage) && ['needs_permission', 'needs_input', 'error'].includes(s.state)) {
      add('session_alert', { sid: s.session_id, title: `${sessionLabel(s)} · ${stateText(s.state)}`, since: s.state_since_ms });
    }
  }
  const prio = {
    session_alert: 0,
    binding_confirm: 1,
    plan_approval: 2,
    triage_ready: 3,
    blocked: 4,
    needs_human_finding: 5,
    delivery_unconfirmed: 6,
    turn_unread: 7,
    feishu_unread: 8,
  };
  return items.sort((a, b) => (prio[a.kind] ?? 10) - (prio[b.kind] ?? 10) || (a.since || 0) - (b.since || 0));
}

export function sessionUnreadAttentionKind(sessionId) {
  if (!sessionId || !Array.isArray(S.attention) || !S.attention.length) return '';
  for (let i = 0; i < S.attention.length; i++) {
    const a = S.attention[i];
    if (a && a.session_id === sessionId && (a.kind === 'turn_unread' || a.kind === 'feishu_unread')) {
      return a.kind;
    }
  }
  return '';
}

export function alertCount() {
  if (
    alertCountCache
    && alertCountCache.sessionsRev === S.sessionsRev
    && alertCountCache.pipelinesRev === S.pipelinesRev
    && alertCountCache.attnRef === S.attention
  ) {
    return alertCountCache.count;
  }
  const count = inboxItems().length;
  alertCountCache = {
    sessionsRev: S.sessionsRev,
    pipelinesRev: S.pipelinesRev,
    attnRef: S.attention,
    count,
  };
  return count;
}

export function knownProjects(hostId = null) {
  const scopeHost = hostId != null && String(hostId).trim() ? String(hostId).trim() : null;
  const set = new Set();
  for (const s of S.sessions.values()) {
    if (scopeHost && hostOf(s) !== scopeHost) continue;
    if (s.git_root) set.add(s.git_root);
    else if (s.cwd) set.add(s.cwd);
  }
  if (!scopeHost || scopeHost === 'local') {
    for (const p of S.pipelines.values()) if (p.project?.root) set.add(p.project.root);
  }
  return [...set];
}

const REWIND_HANDOFF_PENDING_TTL_MS = 60000;

export function markPendingRewindHandoff(sessionId, paneId) {
  const now = Date.now();
  for (const [k, v] of UI.pendingRewindHandoffs.entries()) {
    if (!v || now - v.at > REWIND_HANDOFF_PENDING_TTL_MS) UI.pendingRewindHandoffs.delete(k);
  }
  const entry = { at: now };
  if (sessionId) UI.pendingRewindHandoffs.set(`sid:${sessionId}`, entry);
  if (paneId) UI.pendingRewindHandoffs.set(`pane:${paneId}`, entry);
}

export function hasPendingRewindHandoff(sess) {
  if (!sess) return false;
  const now = Date.now();
  const keys = [`sid:${sess.session_id}`];
  if (sess.pane) keys.push(`pane:${sess.pane}`);
  for (const k of keys) {
    const rec = UI.pendingRewindHandoffs.get(k);
    if (!rec) continue;
    if (now - rec.at <= REWIND_HANDOFF_PENDING_TTL_MS) return true;
    UI.pendingRewindHandoffs.delete(k);
  }
  return false;
}

export function clearPendingRewindHandoff(sess) {
  if (!sess) return;
  if (sess.session_id) UI.pendingRewindHandoffs.delete(`sid:${sess.session_id}`);
  if (sess.pane) UI.pendingRewindHandoffs.delete(`pane:${sess.pane}`);
}

export function migrateSessionSelection(oldId, newId) {
  if (!oldId || !newId || oldId === newId) return;
  if (UI.selSession === oldId) UI.selSession = newId;
  if (UI.arg === oldId || UI.selSession === newId) {
    UI.arg = newId;
    if (UI.view === 'workspace') history.replaceState(null, '', workspaceHash(newId, UI.focusMode));
  }
  const dkOld = `ws:msg:${oldId}`;
  const dkNew = `ws:msg:${newId}`;
  if (UI.drafts.has(dkOld) && !UI.drafts.has(dkNew)) UI.drafts.set(dkNew, UI.drafts.get(dkOld));
  if (UI.attachments.has(oldId) && !UI.attachments.has(newId)) UI.attachments.set(newId, UI.attachments.get(oldId));
  const phOld = `sid:${oldId}`;
  const phNew = `sid:${newId}`;
  if (UI.pendingRewindHandoffs.has(phOld) && !UI.pendingRewindHandoffs.has(phNew)) {
    UI.pendingRewindHandoffs.set(phNew, UI.pendingRewindHandoffs.get(phOld));
    UI.pendingRewindHandoffs.delete(phOld);
  }
  if (UI.optimisticTurns.has(oldId) && !UI.optimisticTurns.has(newId)) {
    UI.optimisticTurns.set(newId, UI.optimisticTurns.get(oldId));
    UI.optimisticTurns.delete(oldId);
  }
  if (S.liveTails.has(oldId) && !S.liveTails.has(newId)) {
    S.liveTails.set(newId, S.liveTails.get(oldId));
    S.liveTails.delete(oldId);
  }
  if (UI.wsShell?.comp?.sid === oldId) {
    UI.wsShell.comp.sid = newId;
    UI.wsShell.comp.ta.dataset.draft = dkNew;
  }
}

export function preserveHydratedMetrics(prev, next) {
  if (!prev?.metrics?.recent_turns?.length || !next?.metrics) return next;
  if (Array.isArray(next.metrics.recent_turns) && next.metrics.recent_turns.length > 0) return next;
  const prevUpd = prev.metrics.updated_ms || 0;
  const nextUpd = next.metrics.updated_ms || 0;
  const prevCnt = prev.metrics.recent_turn_count || prev.metrics.recent_turns.length;
  const nextCnt = next.metrics.recent_turn_count || 0;
  if (prevUpd === nextUpd && prevCnt === nextCnt) {
    return {
      ...next,
      metrics: {
        ...next.metrics,
        recent_turns: prev.metrics.recent_turns,
        recent_turn_count: prevCnt,
        valid_ttft_turn_count: prev.metrics.valid_ttft_turn_count ?? next.metrics.valid_ttft_turn_count,
      },
    };
  }
  return next;
}

let lastSessionCachePruneAt = 0;

/**
 * Throttled (<= 1x per 30s) cleanup of vanished session entries in transient frontend maps.
 * Preserves any non-empty user text drafts or active attachments/selection.
 */
export function pruneStaleSessionCaches(force = false) {
  const now = Date.now();
  if (!force && now - lastSessionCachePruneAt < 30000) return 0;
  lastSessionCachePruneAt = now;
  let removed = 0;
  const keepSid = UI.selSession;
  for (const sid of S.transcripts.keys()) {
    if (sid !== keepSid && !S.sessions.has(sid)) {
      S.transcripts.delete(sid);
      removed++;
    }
  }
  for (const sid of S.liveTails.keys()) {
    if (sid !== keepSid && !S.sessions.has(sid)) {
      S.liveTails.delete(sid);
      removed++;
    }
  }
  for (const [sid, list] of UI.optimisticTurns.entries()) {
    if (sid !== keepSid && !S.sessions.has(sid)) {
      if (Array.isArray(list)) {
        for (let i = 0; i < list.length; i++) {
          if (list[i]?._expireTimer) {
            clearTimeout(list[i]._expireTimer);
            list[i]._expireTimer = 0;
          }
        }
      }
      UI.optimisticTurns.delete(sid);
      removed++;
    }
  }
  for (const [sid, atts] of UI.attachments.entries()) {
    if (sid !== keepSid && !S.sessions.has(sid) && (!Array.isArray(atts) || atts.length === 0)) {
      UI.attachments.delete(sid);
      removed++;
    }
  }
  for (const [dk, val] of UI.drafts.entries()) {
    if (!val && dk.startsWith('ws:msg:')) {
      const sid = dk.slice(7);
      if (sid !== keepSid && !S.sessions.has(sid)) {
        UI.drafts.delete(dk);
        removed++;
      }
    }
  }
  return removed;
}

export function upsertSession(s) {
  if (!s || !s.session_id) return;
  const prev = S.sessions.get(s.session_id);
  const merged = preserveHydratedMetrics(prev, s);
  const mergedIsLegacyTmuxId = /(?:^|:)tmux-%\d+$/.test(merged.session_id);
  if (!merged.is_subagent && merged.pane && merged.state !== 'ended' && (!merged.discovered_only || !mergedIsLegacyTmuxId)) {
    for (const [oldId, old] of S.sessions.entries()) {
      const oldIsLegacyTmuxId = /(?:^|:)tmux-%\d+$/.test(oldId);
      if (
        oldId !== merged.session_id
        && old.pane === merged.pane
        && ((!merged.discovered_only && old.discovered_only) || (!mergedIsLegacyTmuxId && oldIsLegacyTmuxId))
      ) {
        S.sessions.delete(oldId);
        migrateSessionSelection(oldId, merged.session_id);
      }
    }
  }
  if (merged.state === 'ended' && (merged.discovered_only || !UI.showEnded)) {
    S.sessions.delete(merged.session_id);
    if (UI.selSession === merged.session_id) {
      const pane = merged.pane || prev?.pane;
      const repl = pane ? [...S.sessions.values()].find((x) => !x.is_subagent && x.state !== 'ended' && x.pane === pane) : null;
      if (repl) {
        migrateSessionSelection(merged.session_id, repl.session_id);
        APP.loadSessionOutput(repl, { silent: false });
      } else {
        UI.selSession = null;
      }
    }
    bumpSessionsRev();
    return;
  }
  S.sessions.set(merged.session_id, (prev && sessionRecordEqual(prev, merged)) ? prev : merged);
  bumpSessionsRev();
  if (UI.selSession === merged.session_id && merged.state === 'ended' && !UI.showEnded) {
    const pane = merged.pane || prev?.pane;
    const repl = pane ? [...S.sessions.values()].find((x) => !x.is_subagent && x.state !== 'ended' && x.session_id !== merged.session_id && x.pane === pane) : null;
    if (repl) {
      migrateSessionSelection(merged.session_id, repl.session_id);
      APP.loadSessionOutput(repl, { silent: false });
    } else {
      UI.selSession = null;
    }
  }
}

export function hydrateSessions(list) {
  const arr = Array.isArray(list) ? list : [];
  const livePaneOwner = new Map();
  for (let i = 0; i < arr.length; i++) {
    const s = arr[i];
    if (s && s.session_id && !s.is_subagent && !s.discovered_only && s.pane && s.state !== 'ended') {
      livePaneOwner.set(s.pane, s.session_id);
    }
  }
  const next = new Map();
  for (let i = 0; i < arr.length; i++) {
    const s = arr[i];
    if (!s || !s.session_id) continue;
    const owner = (s.discovered_only && s.pane) ? livePaneOwner.get(s.pane) : null;
    if (owner && owner !== s.session_id) {
      if (UI.selSession === s.session_id) migrateSessionSelection(s.session_id, owner);
      continue;
    }
    if (s.state === 'ended' && (s.discovered_only || !UI.showEnded)) continue;
    const old = S.sessions.get(s.session_id);
    const merged = preserveHydratedMetrics(old, s);
    next.set(merged.session_id, (old && sessionRecordEqual(old, merged)) ? old : merged);
  }
  const prevSel = UI.selSession;
  if (prevSel && !next.has(prevSel)) {
    const oldRec = S.sessions.get(prevSel);
    const repl = oldRec?.pane
      ? (livePaneOwner.get(oldRec.pane)
        || [...next.values()].find((x) => !x.is_subagent && x.state !== 'ended' && x.pane === oldRec.pane)?.session_id
        || null)
      : null;
    if (repl && next.has(repl)) migrateSessionSelection(prevSel, repl);
    else UI.selSession = null;
  }
  S.sessions = next;
  bumpSessionsRev();
  pruneStaleSessionCaches();
}

export function upsertPipeline(p) {
  if (p && p.id) {
    S.pipelines.set(p.id, p);
    S.pipelinesRev = (S.pipelinesRev + 1) | 0;
  }
  return p;
}

export function upsertHosts(list) {
  if (!Array.isArray(list)) return;
  const next = new Map();
  for (const h of list) {
    if (h && h.id) next.set(h.id, h);
  }
  S.hosts = next;
}

export function pickDefaultSession() {
  const prevSid = UI.selSession;
  const cur = UI.selSession ? S.sessions.get(UI.selSession) : null;
  if (cur && (UI.showEnded || cur.state !== 'ended')) {
    if (UI.view === 'workspace' && UI.arg && UI.arg !== cur.session_id) {
      UI.arg = cur.session_id;
    }
    return;
  }
  if (UI.view === 'workspace' && UI.arg && S.sessions.has(UI.arg)) {
    const target = S.sessions.get(UI.arg);
    if (target && (UI.showEnded || target.state !== 'ended')) {
      if (UI.selSession !== target.session_id) {
        onLeaveSession(prevSid, target.session_id);
        UI.selSession = target.session_id;
        APP.loadSessionOutput(target, { silent: false });
      }
      return;
    }
  }
  const live = rootSessions();
  const first = live.find(isTmuxSession) || live[0];
  if (first) {
    onLeaveSession(prevSid, first.session_id);
    UI.selSession = first.session_id;
    if (UI.view === 'workspace') UI.arg = first.session_id;
    APP.loadSessionOutput(first, { silent: false });
  } else {
    onLeaveSession(prevSid, null);
    UI.selSession = null;
  }
}

function slashCacheKey(agent, hostId = 'local') {
  const ag = AGENTS.includes(agent) ? agent : 'claude';
  const hid = (hostId && String(hostId).trim()) || 'local';
  return `${hid}:${ag}`;
}

export function slashCommandsFor(agent, hostId = 'local') {
  if (customAgentSpec(agent) || (agent && !AGENTS.includes(agent))) {
    return starfaneSlash();
  }
  const ag = AGENTS.includes(agent) ? agent : 'claude';
  const key = slashCacheKey(ag, hostId);
  if (S.slashCmds.has(key)) return S.slashCmds.get(key);
  return [...fallbackSlash(ag), ...starfaneSlash()];
}

export function modelsForAgent(agent, hostId = 'local') {
  const custom = customAgentSpec(agent);
  if (custom) {
    const effs = custom.effort_flag ? ['low', 'medium', 'high'] : [];
    const defEff = effs.length ? 'high' : '';
    const def = String(custom.default_model || '').trim();
    const list = [];
    const seen = new Set();
    for (const m of custom.models || []) {
      const k = String(m || '').trim();
      if (!k || seen.has(k)) continue;
      seen.add(k);
      list.push({ id: k, label: k, efforts: effs });
    }
    if (def && !seen.has(def)) {
      list.unshift({ id: def, label: L(`${def}（默认）`, `${def} (default)`), efforts: effs });
    }
    return { default: def || list[0]?.id || '', default_effort: defEff, efforts: effs, models: list };
  }
  const fb = FALLBACK_MODELS[agent] || { default: '', default_effort: 'high', efforts: [], models: [] };
  const hid = (hostId && String(hostId).trim()) || 'local';
  const catalog = S.modelsByHost.get(hid) || (hid === 'local' ? S.models : null);
  const src = catalog?.[agent] || fb;
  const def = src.default || fb.default || '';
  const defEff = src.default_effort || fb.default_effort || 'high';
  const agentEffs = Array.isArray(src.efforts) ? src.efforts : fb.efforts;
  const list = [];
  const seen = new Set();
  const push = (id, label, efforts, speedTiers) => {
    const k = String(id || '').trim();
    if (!k || seen.has(k)) return;
    seen.add(k);
    const effs = Array.isArray(efforts) ? efforts : agentEffs;
    const tiers = Array.isArray(speedTiers) ? speedTiers : [];
    list.push({ id: k, label: label || k, efforts: effs, speed_tiers: tiers });
  };
  for (const item of src.models || []) {
    if (typeof item === 'string') push(item, item, agentEffs, []);
    else if (item?.id) push(item.id, item.label || item.id, item.efforts, item.speed_tiers);
  }
  if (def && !seen.has(def)) list.unshift({ id: def, label: L(`${def}（默认）`, `${def} (default)`), efforts: agentEffs, speed_tiers: [] });
  return {
    default: def || list[0]?.id || '',
    default_effort: defEff,
    default_speed_tier: src.default_speed_tier || (agent === 'codex' ? 'default' : ''),
    default_orchestrator: src.default_orchestrator || fb.default_orchestrator || null,
    efforts: agentEffs,
    models: list,
  };
}

export function effortsForModel(mInfo, modelId) {
  if (!modelId || modelId === '__custom__') return mInfo.efforts || [];
  const found = (mInfo.models || []).find((m) => m.id === modelId);
  return found && Array.isArray(found.efforts) ? found.efforts : (mInfo.efforts || []);
}

export function speedTiersForModel(mInfo, modelId) {
  if (!modelId || modelId === '__custom__') return ['default', 'fast', 'ultrafast'];
  const found = (mInfo.models || []).find((m) => m.id === modelId);
  const extra = found && Array.isArray(found.speed_tiers) ? found.speed_tiers : [];
  return ['default', ...extra.filter((t) => t && t !== 'default')];
}

export const DEFAULT_DSH_PERMISSION_MODE = 'workspace-write';

export const DSH_PERMISSION_MODES = [
  {
    id: 'read-only',
    zh: '仅可查看',
    en: 'Read-only',
    descZh: '仅分析与读取工作区文件，改动与命令执行将受限并触发确认。',
    descEn: 'Read-only inspection; file writes and commands require approval.',
  },
  {
    id: 'workspace-write',
    zh: '工作区内修改',
    en: 'Workspace write',
    descZh: '默认推荐：允许在工作区内读写编辑，越界目录与高风险操作仍需确认。',
    descEn: 'Recommended default: edit inside workspace; out-of-scope actions ask.',
  },
  {
    id: 'danger-full-access',
    zh: '完全权限',
    en: 'Full access',
    descZh: '跳过沙盒与交互审批确认，自动放行全部工具调用与 Shell 命令。',
    descEn: 'Bypass sandbox & prompts; auto-approve all tools and commands.',
  },
];

export function normalizeDshPermissionMode(raw) {
  const s = String(raw || '').trim().toLowerCase();
  if (s === 'read-only' || s === 'read_only' || s === 'readonly' || s === 'ro') return 'read-only';
  if (s === 'danger-full-access' || s === 'danger_full_access' || s === 'full-access' || s === 'full' || s === 'bypass') {
    return 'danger-full-access';
  }
  return DEFAULT_DSH_PERMISSION_MODE;
}

export function hydrateSpawnAgent(ag, prefs = loadSpawnPrefs(), hostId = 'local') {
  const mInfo = modelsForAgent(ag, hostId);
  const saved = prefs.by_agent?.[ag] || {};
  const knownIds = new Set(mInfo.models.map((m) => m.id));
  let pickedModel = saved.model || mInfo.default;
  if (pickedModel && !knownIds.has(pickedModel) && saved.model) {
    UI.drafts.set(`sp:modelSel:${ag}`, '__custom__');
    UI.drafts.set('sp:modelCustom', saved.model);
  } else {
    if (!knownIds.has(pickedModel)) pickedModel = mInfo.default;
    UI.drafts.set(`sp:modelSel:${ag}`, pickedModel);
  }
  const effs = effortsForModel(mInfo, UI.drafts.get(`sp:modelSel:${ag}`));
  const wantEff = saved.effort || mInfo.default_effort;
  const eff = effs.includes(wantEff) ? wantEff : (effs.includes(mInfo.default_effort) ? mInfo.default_effort : (effs[0] || ''));
  UI.drafts.set(`sp:effort:${ag}`, eff);
  if (ag === 'codex') {
    const tiers = speedTiersForModel(mInfo, UI.drafts.get(`sp:modelSel:${ag}`));
    const wantTier = saved.speed_tier === 'priority' ? 'fast' : (saved.speed_tier || mInfo.default_speed_tier || 'default');
    const tier = tiers.includes(wantTier) ? wantTier : (tiers.includes('fast') && wantTier === 'ultrafast' ? 'fast' : 'default');
    UI.drafts.set(`sp:speed:${ag}`, tier);
  } else if (ag === 'dsh') {
    UI.drafts.set(`sp:permMode:${ag}`, normalizeDshPermissionMode(saved.permission_mode));
  }
  if (ag === 'agy') {
    const nonOrch = mInfo.models.filter((m) => !isAgyOrchestratorModel(m.id));
    const fallbackExec = nonOrch.some((m) => m.id === 'gemini-helium')
      ? 'gemini-helium'
      : (nonOrch.some((m) => m.id === 'gemini-4-hydrogen') ? 'gemini-4-hydrogen' : 'gemini-helium');
    const defOrch = mInfo.default_orchestrator || {
      planner_model: 'gemini-4-neon',
      planner_effort: 'xhigh',
      executor_model: fallbackExec,
      executor_effort: 'high',
    };
    const savedOrch = saved.orchestrator && typeof saved.orchestrator === 'object' ? saved.orchestrator : {};
    const pickRole = (rawModel, rawEff, fbModel, fbEff) => {
      const mBase = modelBaseOf(String(rawModel || '').trim(), '') || fbModel;
      const validModel = nonOrch.some((m) => m.id === mBase)
        ? mBase
        : (nonOrch.some((m) => m.id === fbModel) ? fbModel : (nonOrch[0]?.id || fbModel));
      const effsForRole = effortsForModel(mInfo, validModel);
      const validEff = effsForRole.includes(rawEff) ? rawEff : (effsForRole.includes(fbEff) ? fbEff : (effsForRole[0] || 'high'));
      return [validModel, validEff];
    };
    const [pm, pe] = pickRole(savedOrch.planner_model, savedOrch.planner_effort, defOrch.planner_model || 'gemini-4-neon', defOrch.planner_effort || 'xhigh');
    const [em, ee] = pickRole(savedOrch.executor_model, savedOrch.executor_effort, defOrch.executor_model || fallbackExec, defOrch.executor_effort || 'high');
    UI.drafts.set('sp:orchPlannerModel', pm);
    UI.drafts.set('sp:orchPlannerEff', pe);
    UI.drafts.set('sp:orchExecModel', em);
    UI.drafts.set('sp:orchExecEff', ee);
  }
}

export function syncsForSession(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid || !Array.isArray(S.sync?.syncs)) return [];
  return S.sync.syncs.filter((item) => item && item.session_id === sid);
}

export function syncOverviewSig(syncObj = S.sync) {
  const av = syncObj?.available ? 1 : 0;
  const ver = syncObj?.version || '';
  const list = Array.isArray(syncObj?.syncs) ? syncObj.syncs : [];
  const items = list
    .map((x) => `${x.id}|${x.session_id || ''}|${x.host_id || ''}|${x.ssh_target || ''}|${x.local_path || ''}|${x.remote_path || ''}|${x.workspace_host || ''}|${x.workspace_group || ''}|${x.status || ''}|${x.paused ? 1 : 0}|${x.paused_by_suspend ? 1 : 0}|${x.conflicts_count || 0}|${x.last_error || ''}`)
    .sort()
    .join(';');
  return `${av}|${ver}|${items}`;
}

export function sessionDisplayGrouping(s) {
  const computeHostId = hostOf(s);
  const nativeGroup = tmuxGroupOf(s);
  const syncs = s?.session_id ? syncsForSession(s.session_id) : [];
  const bound = syncs.find((x) => x && (String(x.workspace_host || '').trim() || String(x.local_path || '').trim()));
  if (bound) {
    const wsHost = String(bound.workspace_host || '').trim() || 'local';
    if (wsHost !== computeHostId) {
      const wsGroup = String(bound.workspace_group || '').trim() || nativeGroup;
      return {
        displayHostId: wsHost,
        displayGroup: wsGroup,
        computeHostId,
        isWorkspaceBound: true,
        sync: bound,
      };
    }
  }
  return {
    displayHostId: computeHostId,
    displayGroup: nativeGroup,
    computeHostId,
    isWorkspaceBound: false,
    sync: syncs[0] || null,
  };
}

export function isAutoSpawnedSession(s) {
  if (!s?.session_id) return false;
  if (Boolean(s?.rollover_to)) return false;
  if (S.autoSpawnedIds instanceof Set && S.autoSpawnedIds.has(s.session_id)) return true;
  // Fallback for suspended / restarted sessions before auto_spawned_ids catches up:
  // starfane-sessions is reserved strictly for agent/pipeline auto-spawned panes.
  return tmuxGroupOf(s) === AGENT_AUTO_TMUX_SESSION;
}

export function autoSpawnedSig(ids = S.autoSpawnedIds) {
  if (!ids) return '';
  const arr = ids instanceof Set ? [...ids] : (Array.isArray(ids) ? ids : []);
  return arr.filter(Boolean).sort().join(',');
}

export function normalizeDiscoveryPolicy(raw) {
  const src = raw && typeof raw === 'object' ? raw : {};
  const toNonNegInt = (v, fallback) => {
    const n = Number(v);
    return Number.isFinite(n) && n >= 0 ? Math.floor(n) : fallback;
  };
  return {
    global_auto_suspend_idle_mins: toNonNegInt(src.global_auto_suspend_idle_mins, 0),
    auto_spawned_idle_suspend_mins: toNonNegInt(src.auto_spawned_idle_suspend_mins, 20),
    auto_spawned_suspended_archive_hours: toNonNegInt(src.auto_spawned_suspended_archive_hours, 12),
    auto_spawned_max_awake_idle_per_host: toNonNegInt(src.auto_spawned_max_awake_idle_per_host, 6),
  };
}

export function discoveryPolicySig(pol = S.discoveryPolicy) {
  const p = normalizeDiscoveryPolicy(pol);
  return `${p.global_auto_suspend_idle_mins}:${p.auto_spawned_idle_suspend_mins}:${p.auto_spawned_suspended_archive_hours}:${p.auto_spawned_max_awake_idle_per_host}`;
}

export function applyDiscoveryState(st) {
  if (!st || typeof st !== 'object') return;
  const rawIds = Array.isArray(st.auto_spawned_ids) ? st.auto_spawned_ids : [];
  S.autoSpawnedIds = new Set(rawIds.map((x) => String(x || '').trim()).filter(Boolean));
  if (st.discovery_policy && typeof st.discovery_policy === 'object') {
    S.discoveryPolicy = normalizeDiscoveryPolicy(st.discovery_policy);
  }
}

export function agentPoliciesDiffSig(policies = S.agentPolicies) {
  if (!policies || typeof policies !== 'object') return '';
  return AGENTS
    .map((ag) => {
      const p = policies[ag];
      if (!p) return `${ag}:`;
      const def = String(p.default_host || '').trim();
      const allow = Array.isArray(p.allowed_hosts)
        ? p.allowed_hosts.map((h) => String(h || '').trim()).filter(Boolean).join(',')
        : '';
      return `${ag}:${def}:${allow}`;
    })
    .join('|');
}

export function canMigrateSession(s) {
  return Boolean(
    s
    && !s.is_subagent
    && s.agent !== 'shell'
    && s.state !== 'ended'
    && S.hosts.size > 1,
  );
}

export function hostBackupsDiffSig(map = S.hostBackups) {
  if (!map || typeof map.entries !== 'function') return '';
  return [...map.values()]
    .filter((b) => b && b.host_id)
    .map((b) => `${b.host_id}|${b.online ? 1 : 0}|${b.live_session_count || 0}|${b.working_count || 0}|${b.has_snapshot ? 1 : 0}|${b.latest_created_ms || 0}|${b.session_count || 0}|${b.window_count || 0}|${b.pane_count || 0}|${b.resumable_agent_count || 0}|${b.suspended_agent_count || 0}|${b.active_agent_count || 0}|${b.non_resumable_agent_count || 0}|${b.zellij_session_count || 0}|${b.reboot_restore_recommended ? 1 : 0}|${b.auto_restore_on_reboot ? 1 : 0}|${(b.non_resumable_sessions || []).join(',')}|${(b.working_sessions || []).join(',')}`)
    .sort()
    .join(';');
}
