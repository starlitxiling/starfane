// starfane web console — Right Inspection Drawer & Modals (Spawn, Pipeline, Auth, Rename Host, Close Window)
import { AGENTS, AGENT_DISPLAY, DEFAULT_TMUX_SESSION, NON_TMUX_GROUP, PLAYBOOK_STAGES, SEVERITIES, effortLabel } from './constants.js';
import { L, getLang, localeTag } from './i18n.js';
import { linkedDocsSig, renderLinkedDocRow } from './linked_docs.js';
import { computeMemoryModalSig, memoryModalBody } from './memory.js';
import { computeSkillModalSig, skillModalBody } from './skills.js';
import {
  authPairModalBody,
  computeAuthModalSig,
  computePairModalSig,
  pairModalBody,
  stopPairCountdownTimer,
} from './pairing.js';
import {
  $,
  agentTag,
  ago,
  btn,
  cacheHitRate,
  cacheHitTone,
  clock,
  codeRefList,
  copyText,
  ctxBar,
  ctxPctOf,
  dur,
  emptyState,
  errText,
  errorBanner,
  evBlocks,
  field,
  fmtBytes,
  fmtHitRate,
  fmtMs,
  fmtTokens,
  h,
  isFin,
  kvGrid,
  metricsSrcLabel,
  modelTag,
  muteUntilLabel,
  pct,
  plainList,
  recoveryStatusRow,
  selectField,
  sessionTotalTokens,
  shorthand,
  skeleton,
  span,
  statusInd,
  toast,
  tpsOf,
  ttftOf,
  ttftTone,
} from './dom.js';
import {
  ApiError,
  act,
  addHostApi,
  api,
  artifact,
  backupHostTmuxApi,
  batchAddSshCandidatesApi,
  batchSessionsApi,
  closeSessionApi,
  connectSSE,
  consumeCodexResetCredit,
  createSyncApi,
  deleteHostApi,
  deleteSyncApi,
  flushSyncApi,
  getMigrationJobApi,
  isCodexDoctorFresh,
  isTmuxSessionsLoading,
  listHostBackupsApi,
  loadAll,
  loadCheckpoints,
  loadCodexDoctor,
  loadCodexThreads,
  loadHandoffs,
  loadHostBackupsStatus,
  loadHostConfigsApi,
  loadModels,
  loadPreview,
  loadQuotaCache,
  loadSessionMetricsApi,
  loadSessionOutput,
  loadSshCandidatesApi,
  loadSyncOverview,
  loadTmuxSessions,
  loadUsage,
  migratePreflightApi,
  pauseHostRetryApi,
  pauseSyncApi,
  preflightHostApi,
  probeHostApi,
  refreshAllQuota,
  refreshQuota,
  refreshReview,
  renameHostApi,
  restoreHostTmuxApi,
  resumeCodexThreadApi,
  resumeSessionApi,
  resumeSyncApi,
  rewindSessionApi,
  sendSessionKeyApi,
  startMigrateSessionApi,
  suspendSessionApi,
  switchSessionModelApi,
  updateDiscoveryPolicyApi,
  updateHostApi,
} from './api.js';
import { expandAttachmentToInput, queueParse, removeAttachment } from './composer.js';
import { openGitDiffModal } from './git_diff.js';
import { getSessionPortsCount, togglePortsPopover } from './ports_popover.js';
import { mdProse, renderMarkdown } from './markdown.js';
import {
  abortRolloverRefine,
  canRolloverSession,
  computeRolloverModalSig,
  openRolloverModal,
  renderRolloverModal,
  resolveRolloverChainHead,
} from './rollover.js';
import {
  APP,
  S,
  UI,
  WINDOW_ZOOM_DEFAULT,
  WINDOW_ZOOM_MAX,
  WINDOW_ZOOM_MIN,
  agentPoliciesDiffSig,
  allSpawnableAgents,
  applyTheme,
  base,
  canMigrateSession,
  canSwitchSessionModel,
  computeScreenZoomKey,
  currentSession,
  customAgentSpec,
  discoveryPolicySig,
  draft,
  effortsForModel,
  enc,
  fmtRtt,
  formatRetryCountdown,
  groupDisplayName,
  hostBackupsDiffSig,
  hostDisplayName,
  hostLatencyInfo,
  hostOf,
  hostRecord,
  hostStatusLabel,
  DSH_PERMISSION_MODES,
  hydrateSpawnAgent,
  isAgyOrchestratorModel,
  normalizeAgyModelIdClient,
  normalizeDshPermissionMode,
  isAutoSpawnedSession,
  isRemoteHost,
  isTmuxSession,
  knownProjects,
  loadSpawnPrefs,
  modelBaseOf,
  modelsForAgent,
  muxKindOf,
  normalizeDiscoveryPolicy,
  paneDisplayId,
  pvKeyOf,
  resetWindowZoom,
  resolvedTheme,
  rootSessions,
  rttTone,
  saveSpawnPrefs,
  setInterceptZoomKeys,
  setQuotaDisplayMode,
  setWindowZoom,
  stepWindowZoom,
  systemTheme,
  sessionAgentId,
  sessionDisplayGrouping,
  sessionLabel,
  matchDshCatalogModel,
  sessionModelDisplay,
  short,
  sortedHosts,
  speedTiersForModel,
  stageName,
  stateText,
  subagentDisplayName,
  subagentsOf,
  syncOverviewSig,
  syncsForSession,
  tmuxGroupOf,
  upsertPipeline,
  workspaceHash,
} from './store.js';
import { formatTerminalText, renderChunkedTerminal } from './terminal.js';
import { dropReasons, effSev, focusBtn, g2Of, g3Of, sevTagCls } from './views.js';

function rttPill(lat) {
  if (!lat?.show || !isFin(lat.rttMs) || lat.rttMs < 0) return null;
  const label = fmtRtt(lat.rttMs);
  if (!label) return null;
  return h('span', {
    class: `tag mono rtt-pill rtt-${rttTone(lat.rttMs)}`,
    title: lat.title || L(`往返延迟 ${label}`, `Round-trip latency ${label}`),
  }, label);
}

function syncPill(syncMs) {
  if (!isFin(syncMs) || syncMs < 0) return null;
  const label = fmtRtt(syncMs);
  if (!label) return null;
  return h('span', {
    class: 'tag mono sync-pill',
    title: L(`远端同步耗时 ${Math.round(syncMs)}ms`, `Remote discovery sync ${Math.round(syncMs)}ms`),
  }, L(`同步 ${label}`, `Sync ${label}`));
}

export function openDrawer(kind, params) {
  UI.mobileSessionsOpen = false;
  UI.drawer = { kind, ...params };
  if (kind === 'session' && params.sessionId) {
    loadHandoffs(params.sessionId);
    if (S.sync?.available === true) loadSyncOverview({ silent: true });
  }
  if (kind === 'terminal' && params.pane) loadPreview(params.pane, { mode: UI.drawerPvLines, silent: false });
  APP.schedule();
}

export function closeDrawer() {
  UI.drawer = null;
  lastDrawerSig = '';
  APP.schedule();
}

function agentPolicyOf(agent) {
  const spec = customAgentSpec(agent);
  if (spec) {
    const allowed = Array.isArray(spec.allowed_hosts) && spec.allowed_hosts.length
      ? spec.allowed_hosts
      : ['local'];
    return {
      default_host: spec.default_host || 'local',
      allowed_hosts: allowed,
    };
  }
  const raw = S.agentPolicies && S.agentPolicies[agent];
  return raw && typeof raw === 'object' ? raw : null;
}

function allowedHostsForAgent(agent) {
  const policy = agentPolicyOf(agent);
  if (!Array.isArray(policy?.allowed_hosts)) return [];
  return policy.allowed_hosts.map((x) => String(x || '').trim()).filter(Boolean);
}

function isHostAllowedForAgent(agent, hostId) {
  const allowed = allowedHostsForAgent(agent);
  return allowed.length === 0 || allowed.includes(hostId);
}

function resolveSpawnTargetHost(agent) {
  const hasMultiHosts = S.hosts.size > 1;
  const fallbackHost = hasMultiHosts && S.hosts.has(hostOf(currentSession()))
    ? hostOf(currentSession())
    : 'local';
  const policy = agentPolicyOf(agent);
  const allowed = allowedHostsForAgent(agent);
  const isAllowed = (hid) => allowed.length === 0 || allowed.includes(hid);
  const defHost = typeof policy?.default_host === 'string' ? policy.default_host.trim() : '';
  const firstAllowed = allowed.find((id) => S.hosts.has(id)) || '';
  const policyHost = (defHost && S.hosts.has(defHost) && isAllowed(defHost))
    ? defHost
    : firstAllowed;
  if (UI.drafts.get('sp:hostManual') === '1') {
    const manualHost = UI.drafts.get('sp:host');
    if (manualHost && S.hosts.has(manualHost) && isAllowed(manualHost)) {
      return manualHost;
    }
  }
  if (policyHost) return policyHost;
  if (hasMultiHosts && S.hosts.has(fallbackHost) && isAllowed(fallbackHost)) {
    return fallbackHost;
  }
  return 'local';
}

export function openSpawnModal() {
  UI.mobileSessionsOpen = false;
  const prefs = loadSpawnPrefs();
  const ag = prefs.last_agent || 'claude';
  UI.drafts.set('sp:agent', ag);
  UI.drafts.delete('sp:host');
  UI.drafts.delete('sp:hostManual');
  UI.drafts.delete('sp:dir');
  UI.drafts.delete('sp:createDir');
  UI.drafts.delete('sp:syncMode');
  UI.drafts.delete('sp:syncHost');
  UI.drafts.delete('sp:syncLocalDir');
  UI.drafts.delete('sp:wsGroup');
  UI.drafts.delete('sp:wsGroupCustom');
  UI.drafts.delete('sp:wsGroupManual');
  UI.drafts.delete('sp:session');
  UI.drafts.delete('sp:sessionSel');
  UI.drafts.delete('sp:sessionCustom');
  UI.spawnMissingDir = null;
  UI.spawnErr = '';
  const { defaultGroup } = rankedHostWorkspaces('local');
  if (defaultGroup) UI.drafts.set('sp:wsGroup', defaultGroup);
  const defaultHost = resolveSpawnTargetHost(ag);
  const availAgents = spawnableAgentsForHost(defaultHost);
  const initAgent = (!availAgents.includes(ag) && availAgents.length) ? availAgents[0] : ag;
  if (initAgent !== ag) UI.drafts.set('sp:agent', initAgent);
  hydrateSpawnAgent(initAgent, prefs, defaultHost);
  UI.drafts.set('sp:host', defaultHost);
  loadModels(defaultHost);
  loadTmuxSessions(defaultHost);
  if (initAgent === 'codex') loadCodexDoctor(defaultHost, { force: true });
  UI.spawnTab = 'new';
  UI.modal = 'spawn';
  APP.schedule();
}

export function canCloseSessionWindow(s) {
  if (!s || s.is_subagent || s.state === 'ended') return false;
  return Boolean(String(s.pane || '').trim() || s.state === 'suspended');
}

export function canSuspendSession(s) {
  return Boolean(s && !s.is_subagent && s.agent !== 'shell' && String(s.pane || '').trim() && s.state !== 'ended' && s.state !== 'suspended');
}

export function canResumeSession(s) {
  return Boolean(s && !s.is_subagent && s.agent !== 'shell' && s.state === 'suspended' && (String(s.pane || '').trim() || s.resume_id));
}

export function windowGroupKeyOf(s) {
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

export function siblingSplitPanesOf(s) {
  const key = windowGroupKeyOf(s);
  if (!key) return [];
  const myPane = String(s.pane || '').trim();
  const out = [];
  for (const other of S.sessions.values()) {
    if (!other || other.session_id === s.session_id) continue;
    if (!canCloseSessionWindow(other)) continue;
    if (myPane && String(other.pane || '').trim() === myPane) continue;
    if (windowGroupKeyOf(other) === key) out.push(other);
  }
  return out;
}

export function openRenameHostModal(hostId) {
  UI.renameHostId = hostId;
  UI.drafts.set('host:rename', hostDisplayName(hostId));
  UI.modal = 'rename-host';
  APP.schedule();
}

export function openSettingsModal() {
  UI.mobileSessionsOpen = false;
  UI.themeMenu = false;
  UI.muteMenu = false;
  UI.modal = 'settings';
  APP.schedule();
}

function computeSettingsModalSig() {
  return `settings|${getLang()}|${S.windowZoom || WINDOW_ZOOM_DEFAULT}|${S.interceptZoomKeys ? 1 : 0}|${computeScreenZoomKey()}|${UI.themePref}|${resolvedTheme()}|${systemTheme()}`;
}

function settingsModalBody() {
  const z = Number(S.windowZoom) || WINDOW_ZOOM_DEFAULT;
  const screenKey = computeScreenZoomKey();
  const presets = [80, 85, 90, 100, 110, 120, 135, 150];
  const themeOpts = [
    ['auto', L('跟随系统', 'System')],
    ['light', L('日间模式', 'Light')],
    ['dark', L('夜间模式', 'Dark')],
  ];
  return h('div', { class: 'modal-shell settings-modal' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('显示与窗口设置', 'Display & Window Settings')),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      h('section', { class: 'settings-sec', 'data-section': 'window-zoom' },
        h('div', { class: 'settings-sec-head' },
          h('div', { class: 'settings-sec-title' }, L('当前窗口独立缩放', 'Per-Window Independent Zoom')),
          h('div', { class: 'row', style: 'gap:6px' },
            span('tag soft-blue mono tabular settings-zoom-live', `${z}%`),
            span('tag mono settings-screen-tag', L(`屏幕 ${screenKey}`, `Screen ${screenKey}`)))),
        h('div', { class: 'settings-zoom-controls' },
          h('button', {
            type: 'button',
            class: 'btn sm settings-zoom-step mono',
            'data-zoom-act': 'out',
            disabled: z <= WINDOW_ZOOM_MIN,
            'aria-label': L('缩小当前窗口 (-5%)', 'Zoom out (-5%)'),
            title: L('缩小 5% (Ctrl/⌘ -)', 'Zoom out 5% (Ctrl/⌘ -)'),
            onclick: () => stepWindowZoom(-1),
          }, '-'),
          h('output', {
            class: 'settings-zoom-readout mono tabular',
            'data-zoom-readout': '1',
            'aria-live': 'polite',
          }, `${z}%`),
          h('button', {
            type: 'button',
            class: 'btn sm settings-zoom-step mono',
            'data-zoom-act': 'in',
            disabled: z >= WINDOW_ZOOM_MAX,
            'aria-label': L('放大当前窗口 (+5%)', 'Zoom in (+5%)'),
            title: L('放大 5% (Ctrl/⌘ +)', 'Zoom in 5% (Ctrl/⌘ +)'),
            onclick: () => stepWindowZoom(1),
          }, '+'),
          btn(L('100% 重置', '100% Reset'), {
            cls: 'sm settings-zoom-reset',
            disabled: z === WINDOW_ZOOM_DEFAULT,
            title: L('重置当前窗口缩放为 100% (Ctrl/⌘ + 0)', 'Reset window zoom to 100% (Ctrl/⌘ + 0)'),
            onclick: () => resetWindowZoom(),
          })),
        h('div', { class: 'chips settings-zoom-presets' },
          ...presets.map((p) => h('button', {
            type: 'button',
            class: `chip tabular${z === p ? ' on' : ''}`,
            'data-zoom-preset': String(p),
            onclick: () => setWindowZoom(p),
          }, `${p}%`))),
        h('label', { class: 'settings-check-row' },
          h('input', {
            type: 'checkbox',
            'data-zoom-intercept': '1',
            checked: Boolean(S.interceptZoomKeys),
            onchange: (e) => setInterceptZoomKeys(e.target.checked),
          }),
          h('span', null, L(
            '拦截 Ctrl/⌘ ± 与 Ctrl+滚轮（多屏多窗口独立缩放）',
            'Intercept Ctrl/⌘ ± & Ctrl+Wheel (independent per-window zoom across monitors)',
          ))),
        h('div', { class: 'settings-zoom-tip' },
          L(
            '提示：请先将 Chrome 浏览器自带缩放保持在 100% 一次，之后不同屏幕上的每个 Starfane 窗口均可独立调节缩放并按屏幕分辨率自动记忆默认值。',
            'Tip: Leave Chrome’s native browser zoom at 100% once so each Starfane window scales independently and remembers its monitor default.',
          ))),
      h('section', { class: 'settings-sec', 'data-section': 'theme' },
        h('div', { class: 'settings-sec-head' },
          h('div', { class: 'settings-sec-title' }, L('外观主题', 'Appearance Theme'))),
        h('div', { class: 'view-seg settings-theme-seg' },
          ...themeOpts.map(([mode, lbl]) => h('button', {
            type: 'button',
            class: UI.themePref === mode ? 'on' : '',
            onclick: () => {
              applyTheme(mode, { persist: true });
              APP.rerender();
            },
          }, lbl))))),
    h('div', { class: 'modal-foot' },
      btn(L('完成', 'Done'), { cls: 'primary', onclick: closeModal })));
}

function resetMachineDraftsFromConfig(cfg = null) {
  const set = (k, v) => UI.drafts.set(`mach:${k}`, v == null ? '' : String(v));
  set('id', cfg?.id || '');
  set('display_name', cfg?.display_name || '');
  set('ssh_target', cfg?.ssh_target || '');
  set('ssh_args', Array.isArray(cfg?.ssh_args) ? cfg.ssh_args.join(' ') : '');
  set('connect_timeout_secs', cfg?.connect_timeout_secs ?? 5);
  set('compression', cfg ? (cfg.compression ? '1' : '0') : '1');
  set('push_watch', cfg ? (cfg.push_watch ? '1' : '0') : '1');
  set('tmux_bin', cfg?.tmux_bin || 'tmux');
  set('tmux_socket', cfg?.tmux_socket || '');
  set('zellij_enabled', cfg ? (cfg.zellij_enabled ? '1' : '0') : '1');
  set('zellij_bin', cfg?.zellij_bin || 'zellij');
  set('include_shell_panes', cfg?.include_shell_panes ? '1' : '0');
  set('auto_restore_on_reboot', cfg?.auto_restore_on_reboot ? '1' : '0');
  set('endpoints', Array.isArray(cfg?.endpoints) ? cfg.endpoints.join('\n') : '');
  set('token', '');
  set('clear_token', '0');
  set('token_env', cfg?.token_env || '');
  set('notify_ownership', cfg?.notify_ownership || '');
  set('auto_suspend_idle_mins', cfg?.auto_suspend_idle_mins ?? '');
  set('bridge_provider', cfg?.bridge_provider || 'custom');
  set('exec_cmd', Array.isArray(cfg?.exec_cmd) ? cfg.exec_cmd.join('\n') : '');
  set('enabled', cfg ? (cfg.enabled ? '1' : '0') : '1');
  set('has_token', cfg?.has_token ? '1' : '0');
}

export function openAddMachineModal(defaultKind = 'ssh') {
  UI.mobileSessionsOpen = false;
  const mm = UI.machineModal;
  mm.mode = 'add';
  mm.editHostId = '';
  mm.kind = ['ssh', 'peer', 'bridge'].includes(defaultKind) ? defaultKind : 'ssh';
  mm.advancedOpen = false;
  mm.confirmDelete = false;
  mm.preflight = null;
  mm.preflightBusy = false;
  mm.err = '';
  mm.sshSearch = '';
  mm.sshSelected = new Set();
  mm.batchBusy = false;
  mm.batchMsg = '';
  resetMachineDraftsFromConfig(null);
  UI.modal = 'machine';
  APP.schedule();
  loadHostConfigsApi({ silent: true });
  loadSshCandidatesApi({ silent: true });
}

export async function openEditMachineModal(hostId) {
  const hid = String(hostId || '').trim();
  if (!hid || hid === 'local') return;
  UI.mobileSessionsOpen = false;
  const mm = UI.machineModal;
  mm.mode = 'edit';
  mm.editHostId = hid;
  mm.advancedOpen = false;
  mm.confirmDelete = false;
  mm.preflight = null;
  mm.preflightBusy = false;
  mm.err = '';
  mm.batchBusy = false;
  mm.batchMsg = '';
  let cfg = (S.hostConfigs || []).find((c) => c.id === hid);
  if (cfg) {
    mm.kind = cfg.kind || 'ssh';
    resetMachineDraftsFromConfig(cfg);
  } else {
    const hRec = S.hosts.get(hid);
    mm.kind = hRec?.kind === 'peer' ? 'peer' : 'ssh';
    resetMachineDraftsFromConfig({ id: hid, display_name: hRec?.display_name || hid, kind: mm.kind, enabled: true });
  }
  UI.modal = 'machine';
  APP.schedule();
  const list = await loadHostConfigsApi({ silent: true });
  const fresh = (list || []).find((c) => c.id === hid);
  if (fresh && UI.modal === 'machine' && UI.machineModal.mode === 'edit' && UI.machineModal.editHostId === hid) {
    mm.kind = fresh.kind || 'ssh';
    resetMachineDraftsFromConfig(fresh);
    APP.schedule();
  }
}

export function openBackupModal(hostId = 'local') {
  const hid = (hostId && String(hostId).trim()) || 'local';
  UI.mobileSessionsOpen = false;
  UI.backupHostId = hid;
  UI.backupMode = 'preserve';
  UI.backupFile = '';
  UI.backupLastReport = null;
  UI.backupSnapshots = [];
  UI.modal = 'backup';
  APP.schedule();
  loadHostBackupsStatus({ silent: true });
  listHostBackupsApi(hid, { silent: true });
}

export function openCloseSessionModal(sessionId) {
  if (!sessionId) return;
  const s = S.sessions.get(sessionId);
  if (!canCloseSessionWindow(s)) return;
  UI.closeSessionId = sessionId;
  UI.modal = 'close-session';
  APP.schedule();
}

let migratePollTimer = 0;
let migratePollJobId = '';
let migratePreflightSeq = 0;

function clearMigratePollTimer() {
  if (migratePollTimer) {
    clearInterval(migratePollTimer);
    migratePollTimer = 0;
  }
  migratePollJobId = '';
}

function syncMigratePollTimer(job) {
  if (UI.modal !== 'migrate' || !job || !job.job_id || (job.status !== 'queued' && job.status !== 'running')) {
    clearMigratePollTimer();
    return;
  }
  if (migratePollJobId === job.job_id && migratePollTimer) return;
  clearMigratePollTimer();
  migratePollJobId = job.job_id;
  migratePollTimer = setInterval(() => {
    if (UI.modal !== 'migrate' || UI.migrateJobId !== job.job_id) {
      clearMigratePollTimer();
      return;
    }
    const latest = S.migrations.get(job.job_id);
    if (latest && latest.status !== 'queued' && latest.status !== 'running') {
      clearMigratePollTimer();
      return;
    }
    getMigrationJobApi(job.job_id).catch((e) => {
      console.debug('migration job poll skipped:', e);
    });
  }, 1000);
}

export async function runMigratePreflight(sessionId, targetHost, { forceDirOverwrite = true } = {}) {
  const sid = String(sessionId || '').trim();
  const hid = String(targetHost || '').trim();
  if (!sid || !hid) return;
  const seq = ++migratePreflightSeq;
  UI.migratePreflightLoading = true;
  UI.migrateErr = '';
  APP.schedule();
  try {
    const customDir = !forceDirOverwrite ? draft('sp/mig:targetDir').trim() : '';
    const report = await migratePreflightApi(sid, {
      target_host: hid,
      ...(customDir ? { target_dir: customDir } : {}),
    });
    if (seq !== migratePreflightSeq || UI.modal !== 'migrate' || UI.migrateSessionId !== sid || draft('sp/mig:host') !== hid) {
      return;
    }
    UI.migratePreflight = report;
    UI.migratePreflightLoading = false;
    if (forceDirOverwrite || !draft('sp/mig:targetDir').trim()) {
      UI.drafts.set('sp/mig:targetDir', report?.suggested_target_dir || report?.target_dir || '');
    }
    const prevMode = UI.drafts.get('sp/mig:mode');
    if (prevMode === 'native' && !report?.can_native) {
      UI.drafts.set('sp/mig:mode', report?.default_mode || 'handoff');
    } else if (!prevMode && report?.default_mode) {
      UI.drafts.set('sp/mig:mode', report.default_mode);
    }
    const prevSync = UI.drafts.get('sp/mig:codeSync');
    if (prevSync === 'rsync' && !report?.can_rsync) {
      UI.drafts.set('sp/mig:codeSync', report?.default_code_sync || 'none');
    } else if (!prevSync && report?.default_code_sync) {
      UI.drafts.set('sp/mig:codeSync', report.default_code_sync);
    }
  } catch (e) {
    if (seq !== migratePreflightSeq || UI.modal !== 'migrate' || UI.migrateSessionId !== sid) return;
    UI.migratePreflightLoading = false;
    UI.migrateErr = errText(e);
  }
  APP.schedule();
}

export function openCleanupModal(scope = null) {
  UI.cleanupScope = scope && scope.hostId
    ? { hostId: String(scope.hostId), group: scope.group != null ? String(scope.group) : null }
    : null;
  UI.cleanupConfirmClose = false;
  UI.cleanupPolicyIdleMins = null;
  UI.cleanupPolicyArchiveHours = null;
  UI.cleanupPolicyCap = null;
  UI.modal = 'cleanup';
  APP.schedule();
}

export function openRewindModal(sessionId, focusTurn = null) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  UI.rewindSessionId = sid;
  UI.rewindTurnIndex = Number.isFinite(Number(focusTurn)) && Number(focusTurn) > 0 ? Number(focusTurn) : null;
  UI.rewindCheckpointId = null;
  UI.rewindErr = '';
  UI.modal = 'rewind';
  APP.schedule();
  loadCheckpoints(sid);
}

function defaultAgyOrchestratorExecModel(nonOrch = [], defOrch = null) {
  const preferred = defOrch?.executor_model;
  if (preferred && (!nonOrch.length || nonOrch.some((m) => m.id === preferred))) return preferred;
  if (nonOrch.some((m) => m.id === 'gemini-helium')) return 'gemini-helium';
  if (nonOrch.some((m) => m.id === 'gemini-4-hydrogen')) return 'gemini-4-hydrogen';
  return preferred || nonOrch[0]?.id || 'gemini-helium';
}

export function openModelSwitchModal(sessionId) {
  const s = sessionId ? S.sessions.get(String(sessionId).trim()) : null;
  if (!canSwitchSessionModel(s)) return;
  const ag = s.custom_agent ? s.custom_agent : (s.agent || 'claude');
  const hid = hostOf(s);
  const mInfo = modelsForAgent(ag, hid);
  const rawModel = String(s.model || '').trim();
  const isOrch = ag === 'agy' && isAgyOrchestratorModel(rawModel);
  const normModel = ag === 'agy' ? normalizeAgyModelIdClient(rawModel) : rawModel;
  const knownIds = new Set((mInfo.models || []).map((m) => m.id));
  const curBase = ag === 'agy' && !isOrch ? modelBaseOf(normModel, s.effort) : normModel;
  const dshMatched = ag === 'dsh' && !s.custom_agent && curBase ? matchDshCatalogModel(mInfo, curBase) : null;
  if (dshMatched?.id) {
    UI.drafts.set('ms:modelSel', dshMatched.id);
    UI.drafts.delete('ms:modelCustom');
  } else if (curBase && knownIds.has(curBase)) {
    UI.drafts.set('ms:modelSel', curBase);
    UI.drafts.delete('ms:modelCustom');
  } else if (curBase) {
    UI.drafts.set('ms:modelSel', '__custom__');
    UI.drafts.set('ms:modelCustom', curBase);
  } else {
    UI.drafts.set('ms:modelSel', mInfo.default || '');
    UI.drafts.delete('ms:modelCustom');
  }
  const pickedModel = UI.drafts.get('ms:modelSel') || mInfo.default || '';
  const effs = effortsForModel(mInfo, pickedModel);
  const curEffRaw = s.effort && s.effort !== 'fixed' ? String(s.effort).toLowerCase() : '';
  const initEff = effs.length
    ? (effs.includes(curEffRaw) ? curEffRaw : (effs.includes(mInfo.default_effort) ? mInfo.default_effort : effs[0]))
    : '';
  UI.drafts.set('ms:effort', initEff);
  if (ag === 'codex') {
    const rawTier = s.service_tier === 'priority' ? 'fast' : (s.service_tier || mInfo.default_speed_tier || 'default');
    const tiers = speedTiersForModel(mInfo, pickedModel);
    UI.drafts.set('ms:speed', tiers.includes(rawTier) ? rawTier : 'default');
  } else {
    UI.drafts.delete('ms:speed');
  }
  if (ag === 'agy') {
    const nonOrch = (mInfo.models || []).filter((m) => !isAgyOrchestratorModel(m.id));
    const fallbackExec = defaultAgyOrchestratorExecModel(nonOrch, mInfo.default_orchestrator);
    const defOrch = mInfo.default_orchestrator || {
      planner_model: 'gemini-4-neon',
      planner_effort: 'xhigh',
      executor_model: fallbackExec,
      executor_effort: 'high',
    };
    const srcOrch = s.agy_orchestrator || defOrch;
    const pickOrchRole = (rawM, rawE, fbM, fbE) => {
      const mId = modelBaseOf(String(rawM || '').trim(), '') || fbM;
      const validM = nonOrch.some((m) => m.id === mId)
        ? mId
        : (nonOrch.some((m) => m.id === fbM) ? fbM : (nonOrch[0]?.id || fbM));
      const roleEffs = effortsForModel(mInfo, validM);
      const eId = roleEffs.includes(rawE) ? rawE : (roleEffs.includes(fbE) ? fbE : (roleEffs[0] || 'high'));
      return [validM, eId];
    };
    const [pm, pe] = pickOrchRole(srcOrch.planner_model, srcOrch.planner_effort, defOrch.planner_model || 'gemini-4-neon', defOrch.planner_effort || 'xhigh');
    const [em, ee] = pickOrchRole(srcOrch.executor_model, srcOrch.executor_effort, fallbackExec, defOrch.executor_effort || 'high');
    UI.drafts.set('ms:orchPlannerModel', pm);
    UI.drafts.set('ms:orchPlannerEff', pe);
    UI.drafts.set('ms:orchExecModel', em);
    UI.drafts.set('ms:orchExecEff', ee);
  }
  UI.drafts.set('ms:saveGlobal', '0');
  UI.modelSwitchSessionId = s.session_id;
  UI.modelSwitchErr = '';
  UI.modelSwitchNeedsFresh = false;
  UI.modal = 'model-switch';
  loadModels(hid);
  APP.schedule();
}

export function openMigrateSessionModal(sessionId) {
  const s = sessionId ? S.sessions.get(sessionId) : null;
  if (!canMigrateSession(s)) return;
  clearMigratePollTimer();
  const srcHost = hostOf(s);
  const candidates = sortedHosts().filter((hRec) => hRec && hRec.id !== srcHost);
  if (candidates.length === 0) return;
  const preferred = candidates.find((hRec) => isHostAllowedForAgent(s.agent, hRec.id) && hRec.status !== 'offline')
    || candidates.find((hRec) => isHostAllowedForAgent(s.agent, hRec.id))
    || candidates[0];
  const targetHost = preferred.id;

  UI.migrateSessionId = s.session_id;
  UI.migratePreflight = null;
  UI.migratePreflightLoading = true;
  UI.migrateJobId = null;
  UI.migrateErr = '';
  UI.drafts.set('sp/mig:host', targetHost);
  UI.drafts.set('sp/mig:targetDir', '');
  UI.drafts.delete('sp/mig:mode');
  UI.drafts.delete('sp/mig:codeSync');
  UI.drafts.set('sp/mig:suspend', '1');
  UI.drafts.delete('sp/mig:tmuxSession');
  UI.drafts.delete('sp/mig:windowName');
  UI.drafts.delete('sp/mig:excludes');
  UI.modal = 'migrate';
  APP.schedule();
  runMigratePreflight(s.session_id, targetHost, { forceDirOverwrite: true });
}

export function closeModal() {
  clearMigratePollTimer();
  stopPairCountdownTimer();
  abortRolloverRefine();
  UI.rollover = null;
  migratePreflightSeq++;
  UI.modal = null;
  UI.pairErr = '';
  UI.pairBaseUrlManual = false;
  UI.renameHostId = null;
  UI.backupHostId = null;
  UI.backupMode = 'preserve';
  UI.backupFile = '';
  UI.backupLastReport = null;
  UI.backupSnapshots = [];
  UI.closeSessionId = null;
  UI.suspendFreshSessionId = null;
  UI.cleanupScope = null;
  UI.cleanupConfirmClose = false;
  UI.cleanupPolicyIdleMins = null;
  UI.cleanupPolicyArchiveHours = null;
  UI.cleanupPolicyCap = null;
  UI.rewindSessionId = null;
  UI.rewindTurnIndex = null;
  UI.rewindCheckpointId = null;
  UI.rewindErr = '';
  UI.modelSwitchSessionId = null;
  UI.modelSwitchErr = '';
  UI.modelSwitchNeedsFresh = false;
  UI.quotaResetConfirm = null;
  UI.spawnMissingDir = null;
  UI.spawnErr = '';
  UI.migrateSessionId = null;
  UI.migratePreflight = null;
  UI.migratePreflightLoading = false;
  UI.migrateJobId = null;
  UI.migrateErr = '';
  lastModalKey = null;
  lastModalCoreSig = '';
  lastModalListSig = '';
  spawnCtrl = null;
  APP.schedule();
}

let lastDrawerSig = '';

function computeDrawerSig(d) {
  const lang = getLang();
  const busySig = [...UI.busy].sort().join(',');
  if (d.kind === 'session') {
    const s = S.sessions.get(d.sessionId);
    const ho = S.handoffs.get(d.sessionId);
    const hRec = s ? hostRecord(hostOf(s)) : null;
    const sessSyncs = S.sync?.available === true ? syncsForSession(d.sessionId) : [];
    const syncSig = S.sync?.available === true
      ? `1:${hRec?.has_ssh_target ? 1 : 0}:${syncOverviewSig({ available: true, version: S.sync?.version || '', syncs: sessSyncs })}`
      : '0';
    const evs = (S.activity || []).filter((e) => e.session_id === d.sessionId || (s?.pane && e.pane === s.pane)).slice(0, 15);
    const cxDocHid = s?.agent === 'codex' && !s.custom_agent ? hostOf(s) : '';
    const cxDoc = cxDocHid ? S.codexDoctorByHost.get(cxDocHid) : null;
    const cxDocFindings = Array.isArray(cxDoc?.findings) ? cxDoc.findings.map((f) => `${f.id}:${f.level}`).join(',') : '';
    const cxDocSig = cxDocHid ? `${S.codexDoctorLoading.has(cxDocHid) ? 1 : 0}:${cxDoc ? `${cxDoc.ok ? 1 : 0}:${cxDoc.warnings || 0}:${cxDoc.errors || 0}:${cxDoc.fix_cmd || ''}:${cxDoc.error || ''}:${cxDocFindings}` : 'none'}` : '';
    return `session|${lang}|${d.sessionId}|${s?.state || ''}|${s?.agent || ''}|${s?.is_subagent ? 1 : 0}|${s?.last_event_ms || 0}|${s?.last_error || ''}|${s?.recovery?.status || ''}|${s?.recovery?.attempt || 0}|${s?.recovery?.next_retry_ms || 0}|${s?.tmux_target || ''}|${s?.pane || ''}|${s?.suspended_at_ms || 0}|${s?.rollover_from || ''}|${s?.rollover_to || ''}|${s?.metrics?.context_used_tokens || 0}|${s?.metrics?.total_output_tokens || 0}|${ho?.state || ''}|${ho?.items?.length || 0}|${evs.map((e) => e.id).join(',')}|${syncSig}|${S.hosts.size}|${hRec?.status || ''}|${cxDocSig}|${busySig}`;
  }
  if (d.kind === 'terminal') {
    const dMode = UI.drawerPvLines;
    const pv = S.previews.get(pvKeyOf(d.pane, dMode));
    return `terminal|${lang}|${d.pane}|${dMode}|${pv?.state || ''}|${pv?.updatedMs || 0}|${pv?.staleErr || ''}|${pv?.err || ''}|${pv?.text?.length || 0}`;
  }
  if (d.kind === 'artifact') {
    const a = S.artifacts.get(d.artifactId);
    return `artifact|${lang}|${d.artifactId}|${a?.state || ''}|${a?.err || ''}|${a?.data ? 1 : 0}`;
  }
  if (d.kind === 'finding') {
    const rev = S.reviews.get(d.reviewId);
    const af = rev?.findings?.find((x) => x.finding.id === d.findingId);
    return `finding|${lang}|${d.reviewId}|${d.findingId}|${d.dropped ? 1 : 0}|${af?.falsifier?.verdict || ''}|${af?.feedback ? 1 : 0}|${busySig}`;
  }
  if (d.kind === 'pipeline') {
    const p = S.pipelines.get(d.pipelineId);
    return `pipeline|${lang}|${d.pipelineId}|${p?.status || ''}|${p?.updated_ms || 0}`;
  }
  if (d.kind === 'outline') {
    const s = S.sessions.get(d.sessionId) || currentSession();
    const prompts = s ? APP.collectUserPrompts(s) : [];
    const docsRes = s ? APP.collectSessionLinkedDocs(s) : { docs: [], sig: '' };
    const lastP = prompts[prompts.length - 1];
    return `outline|${lang}|${s?.session_id || ''}|${prompts.length}|${lastP?.idx ?? ''}:${lastP?.ts_ms ?? ''}|${linkedDocsSig(docsRes.docs)}`;
  }
  if (d.kind === 'docs') {
    const s = S.sessions.get(d.sessionId) || currentSession();
    const docsRes = s ? APP.collectSessionLinkedDocs(s) : { docs: [], sig: '' };
    return `docs|${lang}|${s?.session_id || ''}|${docsRes.sig}`;
  }
  if (d.kind === 'paste') {
    const list = UI.attachments.get(d.sessionId) || [];
    const att = list.find((x) => x.id === d.attachmentId);
    return `paste|${lang}|${d.sessionId}|${d.attachmentId}|${att?.bytes || 0}|${att?.lines || 0}|${att?.path || ''}`;
  }
  return `${d.kind}|${lang}`;
}

export function renderDrawer() {
  const root = $('#drawer-root');
  if (!UI.drawer) {
    lastDrawerSig = '';
    root.className = 'drawer-root';
    root.setAttribute('aria-hidden', 'true');
    root.replaceChildren();
    return;
  }
  const d = UI.drawer;
  const sig = computeDrawerSig(d);
  if (root.classList.contains('open') && lastDrawerSig === sig) return;
  lastDrawerSig = sig;
  const openDetailKeys = new Set([...root.querySelectorAll('details[data-k][open]')].map((x) => x.dataset.k));
  root.className = 'drawer-root open';
  root.setAttribute('aria-hidden', 'false');
  let title = L('详情检查器', 'Inspector');
  let sub = '';
  let body = null;
  if (d.kind === 'session') {
    const s = S.sessions.get(d.sessionId);
    title = s ? L(`会话详情 · ${sessionLabel(s)}`, `Session · ${sessionLabel(s)}`) : L('会话详情', 'Session Inspector');
    sub = s ? s.session_id : '';
    body = s ? drawerSession(s) : emptyState(L('会话不存在', 'Session Not Found'), L('该会话可能已被清理。', 'This session may have been cleaned up.'));
  } else if (d.kind === 'terminal') {
    const dMode = UI.drawerPvLines;
    title = L(`完整终端输出 · ${d.title || d.pane}`, `Full Terminal · ${d.title || d.pane}`);
    sub = `${d.pane} (${dMode === 'all' ? L('全部滚动历史', 'Full scrollback') : L(`最近 ${dMode} 行`, `Last ${dMode} lines`)})`;
    const pv = S.previews.get(pvKeyOf(d.pane, dMode));
    const formatted = pv?.text ? formatTerminalText(pv.text) : '';
    body = !pv || pv.state === 'loading' ? skeleton(8)
      : pv.state === 'err' ? errorBanner(L(`读取终端失败：${pv.err}`, `Failed to read terminal: ${pv.err}`), L('重试', 'Retry'), () => loadPreview(d.pane, { mode: dMode }))
      : h('div', { class: 'stack-sm' },
        pv.staleErr ? h('div', { class: 'stale-banner' },
          h('span', { class: 'stale-banner-msg' },
            h('i', { class: 'dot dot-degraded' }),
            span(null, L(`刷新受阻，正显示缓存终端输出：${pv.staleErr}`, `Refresh failed — showing cached terminal output: ${pv.staleErr}`))),
          btn(L('重试', 'Retry'), { cls: 'xs', onclick: () => loadPreview(d.pane, { mode: dMode, silent: false }) })) : null,
        h('div', { class: 'row', style: 'justify-content:space-between' },
          span('muted tabular', L(`共 ${formatted ? formatted.split('\n').length : 0} 行 · 更新于 ${clock(pv.updatedMs)}`, `${formatted ? formatted.split('\n').length : 0} lines · Updated ${clock(pv.updatedMs)}`)),
          h('div', { class: 'row-nowrap', style: 'gap:6px' },
            h('div', { class: 'view-seg' }, [1000, 'all'].map((m) => h('button', {
              type: 'button',
              class: dMode === m ? 'on' : '',
              onclick: () => { UI.drawerPvLines = m; loadPreview(d.pane, { mode: m }); APP.schedule(); },
            }, m === 'all' ? L('全部历史', 'All history') : L(`${m} 行`, `${m} lines`)))),
            btn(L('刷新', 'Refresh'), { cls: 'sm', onclick: () => loadPreview(d.pane, { mode: dMode }) }))),
        formatted ? h('div', { class: 'callout', style: 'background:var(--terminal-bg)' }, renderChunkedTerminal(formatted)) : h('pre', { class: 'code-block' }, L('（无输出）', '(no output)')));
  } else if (d.kind === 'artifact') {
    title = d.title || L(`工件 · ${d.artifactId}`, `Artifact · ${d.artifactId}`);
    sub = d.artifactId;
    body = drawerArtifact(d.artifactId);
  } else if (d.kind === 'finding') {
    const rev = S.reviews.get(d.reviewId);
    const af = rev?.findings?.find((x) => x.finding.id === d.findingId);
    title = af ? L(`评审条目 · ${af.finding.id}`, `Finding · ${af.finding.id}`) : L('评审详情', 'Finding Inspector');
    sub = `${d.reviewId}`;
    body = rev && af ? drawerFinding(rev, af, d.dropped) : skeleton(4);
  } else if (d.kind === 'pipeline') {
    const p = S.pipelines.get(d.pipelineId);
    title = p ? L(`流程元数据 · ${p.id}`, `Pipeline Metadata · ${p.id}`) : L('流程元数据', 'Pipeline Metadata');
    sub = p ? p.goal : '';
    body = p ? drawerPipeline(p) : emptyState(L('未找到流程', 'Pipeline Not Found'));
  } else if (d.kind === 'outline') {
    const s = S.sessions.get(d.sessionId) || currentSession();
    const prompts = s ? APP.collectUserPrompts(s) : [];
    title = L(`提问目录（${prompts.length}）`, `Prompt Outline (${prompts.length})`);
    sub = s ? sessionLabel(s) : '';
    body = s ? drawerOutline(s, prompts) : emptyState(L('会话不存在', 'Session Not Found'), L('该会话可能已被清理。', 'This session may have been cleaned up.'));
  } else if (d.kind === 'docs') {
    const s = S.sessions.get(d.sessionId) || currentSession();
    const docsRes = s ? APP.collectSessionLinkedDocs(s) : { docs: [] };
    title = L(`关联文档（${docsRes.docs.length}）`, `Linked Docs (${docsRes.docs.length})`);
    sub = s ? sessionLabel(s) : '';
    body = s ? drawerLinkedDocs(docsRes.docs) : emptyState(L('会话不存在', 'Session Not Found'), L('该会话可能已被清理。', 'This session may have been cleaned up.'));
  } else if (d.kind === 'paste') {
    const list = UI.attachments.get(d.sessionId) || [];
    const att = list.find((x) => x.id === d.attachmentId);
    title = att ? att.title : L('附件预览', 'Attachment Preview');
    const tokPre = att?.token ? `${att.token} · ` : '';
    sub = att ? (att.kind === 'image' ? `${tokPre}${att.mime || 'image'} · ${fmtBytes(att.bytes)}` : `${tokPre}${L(`${att.lines} 行`, `${att.lines} lines`)} · ${fmtBytes(att.bytes)}`) : '';
    body = att ? drawerPaste(d.sessionId, att) : emptyState(L('附件已移除', 'Attachment Removed'), L('该附件已被发送或删除。', 'This attachment was sent or deleted.'));
  }
  root.replaceChildren(
    h('div', { class: 'drawer-backdrop', onclick: closeDrawer }),
    h('aside', { class: 'drawer-panel', role: 'dialog', 'aria-label': title },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      h('div', { class: 'drawer-head' },
        h('div', { class: 'grow' }, h('h3', null, title), sub ? h('div', { class: 'muted mono', style: 'font-size:12px;margin-top:2px' }, sub) : null),
        btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeDrawer })),
      h('div', { class: 'drawer-body' }, body)));
  if (openDetailKeys.size) {
    for (const det of root.querySelectorAll('details[data-k]')) {
      if (openDetailKeys.has(det.dataset.k)) det.open = true;
    }
  }
}

function drawerLinkedDocs(docs) {
  if (!Array.isArray(docs) || !docs.length) {
    return emptyState(
      L('暂无关联文档', 'No Linked Docs'),
      L('当前对话中尚未检测到协作文档链接。', 'No linked document URLs detected in this conversation yet.'),
    );
  }
  return h('div', { class: 'docs-drawer-list' }, ...docs.map((d) => renderLinkedDocRow(d, { variant: 'drawer' })));
}

function drawerOutline(s, prompts) {
  const docsRes = APP.collectSessionLinkedDocs(s);
  const docsSection = docsRes.docs.length
    ? h('div', { class: 'docs-drawer-sec' },
      h('div', { class: 'docs-drawer-sec-head' },
        span('docs-drawer-sec-title', L(`关联文档 · ${docsRes.docs.length}`, `Linked Docs · ${docsRes.docs.length}`))),
      h('div', { class: 'docs-drawer-list' }, ...docsRes.docs.map((d) => renderLinkedDocRow(d, { variant: 'drawer' }))))
    : null;
  if (!prompts.length) {
    if (docsSection) return h('div', { class: 'stack-sm' }, docsSection);
    return emptyState(
      L('暂无提问记录', 'No Prompts Yet'),
      L('当前会话尚未检测到用户提问记录。', 'No user prompts detected in this session yet.'),
    );
  }
  const fk = `pjump:${s.session_id}`;
  const listEl = h('div', { class: 'outline-drawer-list' });
  const activeIdx = UI.wsShell?.rail?._activeIdx || String(prompts[prompts.length - 1].idx);
  const renderList = () => {
    const q = draft(fk).trim().toLowerCase();
    const filtered = q
      ? prompts.filter((p) => p.text.toLowerCase().includes(q) || `#${p.idx}`.includes(q))
      : prompts;
    if (!filtered.length) {
      listEl.replaceChildren(h('div', { class: 'muted', style: 'padding:16px;text-align:center;font-size:13px' }, L('无匹配提问', 'No matching prompts')));
      return;
    }
    const frag = document.createDocumentFragment();
    for (let i = 0; i < filtered.length; i++) {
      const p = filtered[i];
      const idxStr = String(p.idx);
      const isCur = idxStr === activeIdx;
      frag.appendChild(h('button', {
        type: 'button',
        class: `outline-item outline-drawer-item${isCur ? ' active' : ''}`,
        'data-turn-idx': idxStr,
        onclick: () => {
          closeDrawer();
          APP.jumpToPrompt(p.idx);
        },
      },
      h('div', { class: 'outline-item-top' },
        span('outline-item-idx', `#${p.idx}`),
        p.ts_ms ? span('tabular', clock(p.ts_ms)) : null),
      h('div', { class: 'outline-item-text' }, p.text)));
    }
    listEl.replaceChildren(frag);
  };
  const filterInp = prompts.length > 6 ? (() => {
    const inp = field(fk, {
      class: 'inp',
      type: 'search',
      placeholder: L('过滤提问…', 'Filter prompts…'),
      'aria-label': L('过滤提问', 'Filter prompts'),
      autocomplete: 'off',
    });
    inp.addEventListener('input', renderList);
    return inp;
  })() : null;
  renderList();
  return h('div', { class: 'stack-sm' }, docsSection, filterInp, listEl);
}

const hydratedMetricsReqKey = new Map();

function drawerMetricsCard(m, s = null) {
  const pctVal = ctxPctOf(m);
  const tpsVal = tpsOf(m);
  const ttftVal = ttftOf(m);
  const avgTtftVal = isFin(m?.avg_ttft_ms) && m.avg_ttft_ms > 0 ? m.avg_ttft_ms : null;
  const turns = Array.isArray(m?.recent_turns) ? m.recent_turns : [];
  const expectedTurns = turns.length > 0 ? turns.length : (isFin(m?.recent_turn_count) ? m.recent_turn_count : 0);
  const validCnt = turns.length > 0
    ? turns.filter((t) => isFin(t?.ttft_ms) && t.ttft_ms > 0).length
    : (isFin(m?.valid_ttft_turn_count) ? m.valid_ttft_turn_count : 0);
  if (s?.session_id && turns.length === 0 && expectedTurns > 0) {
    const reqKey = `${m?.updated_ms || 0}:${expectedTurns}`;
    if (hydratedMetricsReqKey.get(s.session_id) !== reqKey) {
      hydratedMetricsReqKey.set(s.session_id, reqKey);
      loadSessionMetricsApi(s.session_id);
    }
  }
  const hasUsed = isFin(m?.context_used_tokens);
  const hasWin = isFin(m?.context_window_tokens) && m.context_window_tokens > 0;
  let ctxVal = '—';
  if (hasUsed && hasWin && pctVal != null) ctxVal = `${fmtTokens(m.context_used_tokens)} / ${fmtTokens(m.context_window_tokens)} (${Math.round(pctVal)}%)`;
  else if (pctVal != null) ctxVal = `${Math.round(pctVal)}%`;
  else if (hasUsed) ctxVal = fmtTokens(m.context_used_tokens);
  const latestTtftTone = ttftVal != null ? ttftTone(ttftVal) : 'ok';
  const latestTtftCls = latestTtftTone === 'fast' ? ' ttft-fast' : latestTtftTone === 'slow' ? ' ttft-slow' : '';
  const avgTtftTone = avgTtftVal != null ? ttftTone(avgTtftVal) : 'ok';
  const avgTtftCls = avgTtftTone === 'fast' ? ' ttft-fast' : avgTtftTone === 'slow' ? ' ttft-slow' : '';
  const avgTtftText = avgTtftVal != null
    ? (validCnt > 0
      ? L(`${fmtMs(avgTtftVal)} (${validCnt} 次)`, `${fmtMs(avgTtftVal)} (${validCnt} ${validCnt === 1 ? 'turn' : 'turns'})`)
      : fmtMs(avgTtftVal))
    : '—';
  const lastTurn = isFin(m?.last_output_tokens) || isFin(m?.last_duration_ms)
    ? `${isFin(m?.last_output_tokens) ? `${fmtTokens(m.last_output_tokens)} tokens` : '—'} · ${isFin(m?.last_duration_ms) ? fmtMs(m.last_duration_ms) : '—'}`
    : '—';
  const tot = sessionTotalTokens(m);
  const cacheRead = isFin(m?.total_cache_read_tokens) && m.total_cache_read_tokens > 0 ? m.total_cache_read_tokens : null;
  const drawerHit = cacheRead != null ? cacheHitRate(m?.total_input_tokens, cacheRead) : null;
  const totals = isFin(m?.total_input_tokens) || isFin(m?.total_output_tokens)
    ? L(
      `输入 ${fmtTokens(m?.total_input_tokens)} / 输出 ${fmtTokens(m?.total_output_tokens)}${cacheRead != null ? `（缓存 ${fmtTokens(cacheRead)}${drawerHit != null ? ` · 命中率 ${fmtHitRate(drawerHit)}` : ''}）` : ''}`,
      `In ${fmtTokens(m?.total_input_tokens)} / Out ${fmtTokens(m?.total_output_tokens)}${cacheRead != null ? ` (cache ${fmtTokens(cacheRead)}${drawerHit != null ? ` · ${fmtHitRate(drawerHit)} hit` : ''})` : ''}`,
    )
    : '—';
  const srcLine = m?.source && m.source !== 'none'
    ? `${metricsSrcLabel(m.source)}${m.updated_ms ? ` · ${clock(m.updated_ms)}` : ''}`
    : L('暂无遥测数据', 'No telemetry data yet');
  const turnHistoryEl = turns.length > 0
    ? h('div', { class: 'turn-metrics-wrap' },
      h('div', { class: 'turn-metrics-head' },
        L(`每次首字与速度记录（最近 ${turns.length} 次）`, `Per-turn TTFT & speed (last ${turns.length})`)),
      h('div', { class: 'turn-metrics-scroll' },
        h('table', { class: 'turn-metrics-table' },
          h('thead', null,
            h('tr', null,
              h('th', null, L('时间', 'Time')),
              h('th', null, L('首字', 'TTFT')),
              h('th', null, L('速度', 'Speed')),
              h('th', null, L('输出 / 耗时', 'Output / Duration')))),
          h('tbody', null,
            [...turns].reverse().map((t) => {
              const hasTtft = isFin(t?.ttft_ms) && t.ttft_ms > 0;
              const tone = hasTtft ? ttftTone(t.ttft_ms) : 'ok';
              const ttftCls = tone === 'fast' ? 'ttft-fast' : tone === 'slow' ? 'ttft-slow' : '';
              const hasTps = isFin(t?.tps) && t.tps > 0;
              const outText = isFin(t?.output_tokens) ? fmtTokens(t.output_tokens) : '—';
              const durText = isFin(t?.duration_ms) && t.duration_ms > 0 ? fmtMs(t.duration_ms) : '—';
              return h('tr', null,
                h('td', { class: 'muted' }, t?.ts_ms ? clock(t.ts_ms) : '—'),
                h('td', { class: ttftCls || null }, hasTtft ? fmtMs(t.ttft_ms) : '—'),
                h('td', null, hasTps ? `${t.tps.toFixed(1)} tok/s` : '—'),
                h('td', { class: 'muted' }, `${outText} / ${durText}`));
            })))))
    : (expectedTurns > 0
      ? h('div', { class: 'turn-metrics-wrap' },
        h('div', { class: 'muted', style: 'font-size:12px;padding:6px 2px' },
          L(`正在加载最近 ${expectedTurns} 轮首字与速度明细…`, `Loading ${expectedTurns} recent turn metrics…`)))
      : null);
  return h('div', { class: 'metrics-card' },
    h('div', { class: 'sec-h', style: 'margin:0' }, L('性能与上下文', 'Performance & Context')),
    kvGrid([
      [L('上下文占用', 'Context usage'), h('span', { class: 'row tabular' }, ctxVal, pctVal != null ? ctxBar(pctVal, false) : null)],
      [L('生成速度 (TPS)', 'Generation speed (TPS)'), h('span', { class: 'tabular', title: L('含思考与可见输出 token', 'Includes thinking and visible output tokens') }, tpsVal != null ? `${tpsVal.toFixed(1)} tok/s` : '—')],
      [L('最近首字延迟 (TTFT)', 'Latest TTFT'), span(`tabular${latestTtftCls}`, ttftVal != null ? fmtMs(ttftVal) : '—')],
      [L('平均首字延迟', 'Average TTFT'), span(`tabular${avgTtftCls}`, avgTtftText)],
      [L('速度统计样本', 'Speed sample'), span('tabular', lastTurn)],
      [L('会话总消耗', 'Session total'), tot != null ? span('tabular', `${fmtTokens(tot)} tokens`) : span('muted', '—')],
      [L('用量明细', 'Token breakdown'), span('tabular', totals)],
      [L('数据来源', 'Telemetry source'), span('tabular muted', srcLine)],
    ]),
    turnHistoryEl);
}

function syncStateMeta(rec) {
  if (rec.paused_by_suspend) {
    return { cls: 'tag soft-plum', label: L('休眠已暂停', 'Paused by suspend') };
  }
  if (rec.status === 'conflict' || (rec.conflicts_count || 0) > 0) {
    const cnt = rec.conflicts_count || 0;
    return {
      cls: 'tag soft-red',
      label: cnt > 0 ? L(`冲突 (${cnt})`, `Conflict (${cnt})`) : L('冲突', 'Conflict'),
    };
  }
  if (rec.status === 'paused' || rec.paused) {
    return { cls: 'tag soft-amber', label: L('已暂停', 'Paused') };
  }
  if (rec.status === 'synced') {
    return { cls: 'tag soft-green', label: L('已同步', 'Synced') };
  }
  if (rec.status === 'connecting' || rec.status === 'scanning' || rec.status === 'staging') {
    const lbl = {
      connecting: L('连接中', 'Connecting'),
      scanning: L('扫描中', 'Scanning'),
      staging: L('传输中', 'Staging'),
    }[rec.status];
    return { cls: 'tag soft-blue', label: lbl };
  }
  if (rec.status === 'disconnected' || rec.status === 'error') {
    return {
      cls: 'tag soft-red',
      label: rec.status === 'error' ? L('同步异常', 'Error') : L('已断开', 'Disconnected'),
    };
  }
  return { cls: 'tag', label: rec.raw_status || L('未知', 'Unknown') };
}

function drawerSessionSyncSection(s, hRec) {
  if (S.sync?.available !== true) return null;
  const sessionSyncs = syncsForSession(s.session_id);
  const canAttach = Boolean(!s.is_subagent && s.state !== 'ended' && hRec?.has_ssh_target);
  if (!hRec?.has_ssh_target && sessionSyncs.length === 0) return null;
  if (sessionSyncs.length === 0 && !canAttach) return null;

  const syncDraftKey = `sync-attach:${s.session_id}`;
  const submitAttach = async () => {
    const localPath = draft(syncDraftKey).trim();
    if (!localPath) {
      toast(L('请输入本地目录路径', 'Please enter a local directory path'), 'warn');
      return;
    }
    const res = await createSyncApi({
      session_id: s.session_id,
      local_path: localPath,
      remote_path: s.cwd || s.git_root || undefined,
    });
    if (res) {
      UI.drafts.delete(syncDraftKey);
      APP.schedule();
    }
  };

  return h('div', { class: 'stack-xs' },
    h('div', { class: 'sec-h' }, L('双向文件同步（Mutagen）', 'File Sync (Mutagen)')),
    sessionSyncs.length > 0
      ? sessionSyncs.map((rec) => {
        const meta = syncStateMeta(rec);
        const isPaused = Boolean(rec.paused || rec.paused_by_suspend);
        return h('div', { class: 'drawer-sync-card' },
          h('div', { class: 'drawer-sync-head' },
            h('div', { class: 'row', style: 'gap:6px' },
              span(meta.cls, meta.label),
              rec.paused_by_suspend && (rec.conflicts_count || 0) > 0
                ? span('tag soft-red', L(`冲突 (${rec.conflicts_count})`, `Conflict (${rec.conflicts_count})`))
                : null),
            h('code', { class: 'drawer-sync-id' }, rec.id)),
          h('div', { class: 'drawer-sync-paths mono' }, `${rec.local_path} <-> ${rec.ssh_target}:${rec.remote_path}`),
          rec.last_error ? h('div', { class: 'drawer-sync-err' }, rec.last_error) : null,
          h('div', { class: 'drawer-sync-acts' },
            isPaused
              ? btn(L('恢复', 'Resume'), { cls: 'xs primary', busyKey: `sync-resume:${rec.id}`, onclick: () => resumeSyncApi(rec.id) })
              : btn(L('暂停', 'Pause'), { cls: 'xs', busyKey: `sync-pause:${rec.id}`, onclick: () => pauseSyncApi(rec.id) }),
            btn(L('立即同步', 'Flush'), { cls: 'xs', busyKey: `sync-flush:${rec.id}`, onclick: () => flushSyncApi(rec.id) }),
            btn(L('解绑', 'Detach'), { cls: 'xs ghost danger', busyKey: `sync-del:${rec.id}`, onclick: () => deleteSyncApi(rec.id) })));
      })
      : h('div', { class: 'drawer-sync-card' },
        h('div', { class: 'muted', style: 'font-size:12.5px' },
          L(`将本机目录与远端 ${s.cwd || s.git_root || '工作目录'} 建立 Mutagen 双向同步：`, `Attach a local directory to remote ${s.cwd || s.git_root || 'working dir'} via Mutagen:`)),
        h('div', { class: 'drawer-sync-attach' },
          (() => {
            const inp = field(syncDraftKey, {
              class: 'inp sm mono grow',
              placeholder: L('本机目录，如 /Users/you/work/repo', 'Local dir, e.g. /Users/you/work/repo'),
              autocomplete: 'off',
            });
            inp.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); submitAttach(); } });
            return inp;
          })(),
          btn(L('绑定双向同步', 'Attach Sync'), {
            cls: 'sm primary',
            busyKey: `sync-create:${s.session_id}`,
            onclick: submitAttach,
          }))));
}

function drawerSession(s) {
  const subs = subagentsOf(s.session_id);
  const ho = S.handoffs.get(s.session_id);
  const evs = S.activity.filter((e) => e.session_id === s.session_id || (s.pane && e.pane === s.pane)).slice(0, 15);
  const hid = hostOf(s);
  const remote = isRemoteHost(hid);
  const hRec = hostRecord(hid);
  const hStatus = hRec?.status || 'online';
  const hKind = hRec?.kind || (remote ? 'ssh' : 'local');
  const hUnhealthy = remote && (hStatus === 'degraded' || hStatus === 'offline');
  const retryPaused = Boolean(hRec?.retry_paused);
  const retryCd = hUnhealthy && !retryPaused ? formatRetryCountdown(hRec?.next_retry_ms) : '';
  const closable = canCloseSessionWindow(s);
  const suspendable = canSuspendSession(s);
  const resumable = canResumeSession(s);
  const isSplit = closable && siblingSplitPanesOf(s).length > 0;
  const portsCnt = getSessionPortsCount(s.session_id);
  const docsCnt = (APP.collectSessionLinkedDocs?.(s)?.docs || []).length;
  return h('div', { class: 'stack' },
    h('div', { class: 'drawer-controls' },
      s.pane ? focusBtn(s.session_id, 'sm') : null,
      h('a', {
        class: 'btn sm ghost',
        href: workspaceHash(s.session_id, true),
        target: '_blank',
        rel: 'noopener',
        title: L('在新浏览器标签页中以专注模式打开此会话', 'Open this session in a new focused browser tab'),
      }, L('新标签专注', 'Focus Tab ↗')),
      (!s.is_subagent && s.agent !== 'shell') ? btn('Git Diff', {
        cls: 'ghost sm',
        title: L('查看当前工作区 Git 改动与行级评审', 'Inspect workspace Git diff & inline review'),
        onclick: () => { closeDrawer(); openGitDiffModal(s.session_id); },
      }) : null,
      (!s.is_subagent && s.agent !== 'shell') ? btn(L('回溯', 'Rewind'), {
        cls: 'ghost sm',
        title: L('打开时空回溯 (/rewind)', 'Open Rewind Timeline (/rewind)'),
        onclick: () => { closeDrawer(); openRewindModal(s.session_id); },
      }) : null,
      canRolloverSession(s) ? btn(L('⇄ 接力新开', '⇄ Rollover'), {
        cls: 'ghost sm',
        title: L('接力新开（继承记忆）：提炼高密度交接摘要，原位休眠旧进程释放内存并开启全新上下文', 'Roll over to a fresh session carrying a compact handoff summary'),
        onclick: () => { closeDrawer(); openRolloverModal(s.session_id); },
      }) : null,
      btn(portsCnt > 0 ? L(`端口 · ${portsCnt}`, `Ports · ${portsCnt}`) : L('开发端口', 'Ports'), {
        cls: `ghost sm${portsCnt > 0 ? ' drawer-ports-has' : ''}`,
        title: L('查看该会话监听中的开发端口与预览入口', 'Inspect dev ports & preview URLs for this session'),
        onclick: () => { closeDrawer(); togglePortsPopover(s.session_id); },
      }),
      docsCnt > 0 ? btn(L(`关联文档 · ${docsCnt}`, `Docs · ${docsCnt}`), {
        cls: 'ghost sm',
        title: L(`查看本对话关联的 ${docsCnt} 个文档`, `View ${docsCnt} linked docs in this conversation`),
        onclick: () => openDrawer('docs', { sessionId: s.session_id }),
      }) : null,
      (s.state === 'error' || s.state === 'needs_permission' || s.state === 'needs_input' || s.last_error)
        ? btn(L('清除异常状态', 'Clear error state'), { cls: 'sm danger', busyKey: `ack:${s.session_id}`, onclick: () => APP.ackSessionError(s) }) : null,
      btn(L('手动刷新', 'Refresh'), { cls: 'sm', onclick: () => { loadSessionOutput(s, { silent: false, forcePreview: true, force: true }); toast(L('已刷新会话输出', 'Session output refreshed')); } }),
      s.pane ? btn(L('完整终端日志', 'Full Terminal Log'), { cls: 'ghost sm', onclick: () => openDrawer('terminal', { pane: s.pane, title: sessionLabel(s) }) }) : null,
      suspendable ? btn(L('休眠', 'Suspend'), {
        cls: 'sm',
        busyKey: `suspend:${s.session_id}`,
        title: L('结束当前 Agent 进程释放 CPU/内存，保留终端窗口并支持原地恢复原会话', 'Exit the agent process to save CPU/RAM while keeping the pane and conversation resumable'),
        onclick: () => suspendSessionApi(s.session_id),
      }) : null,
      resumable ? btn(s.resume_id ? L('唤醒原会话', 'Wake session') : L('唤醒会话', 'Relaunch session'), {
        cls: 'sm primary',
        busyKey: `resume:${s.session_id}`,
        title: s.resume_id
          ? L('原地唤醒并恢复原会话上下文', 'Wake and resume this conversation in-place')
          : L('在保留的终端窗格中重新启动该 Agent 会话', 'Relaunch a fresh session inside the kept pane'),
        onclick: () => resumeSessionApi(s.session_id),
      }) : null,
      canSwitchSessionModel(s) ? btn(L('切换模型', 'Switch Model'), {
        cls: 'sm',
        title: L('切换当前会话的模型、思考强度或 AGY Orchestrator 双模型配对', 'Switch model, reasoning effort, or AGY Orchestrator planner/executor pair'),
        onclick: () => openModelSwitchModal(s.session_id),
      }) : null,
      canMigrateSession(s) ? btn(L('转移主机', 'Migrate'), {
        cls: 'sm',
        title: L('将当前会话上下文与代码迁移到其他主机继续', 'Migrate this session conversation and workspace to another host'),
        onclick: () => openMigrateSessionModal(s.session_id),
      }) : null,
      closable ? btn(isSplit ? L('关闭窗格', 'Close pane') : L('关闭窗口', 'Close window'), {
        cls: 'ghost sm danger',
        title: isSplit
          ? L('终止并关闭当前窗格（同窗口其他分屏不受影响）', 'Terminate and close this pane (other split panes stay open)')
          : L('终止并关闭该终端窗口', 'Terminate and close this terminal window'),
        onclick: () => openCloseSessionModal(s.session_id),
      }) : null,
      h('label', { class: 'row muted', style: 'cursor:pointer;font-size:12.5px;margin-left:auto' },
        h('input', { type: 'checkbox', checked: UI.autoRefreshPreview, onchange: (e) => { UI.autoRefreshPreview = e.target.checked; APP.rerender(); } }), L('自动刷新', 'Auto-refresh'))),
    hUnhealthy ? h('div', { class: `callout ${retryPaused ? '' : hStatus === 'offline' ? 'err' : 'warn'} drawer-host-banner` },
      h('div', { class: 'stack-xs grow', style: 'min-width:0' },
        h('div', { class: 'row', style: 'gap:6px' },
          span(`tag ${hStatus === 'offline' ? 'soft-red' : 'soft-amber'}`, hostStatusLabel(hStatus)),
          h('strong', { style: 'font-size:12.5px' }, hostDisplayName(hid, s)),
          retryPaused
            ? span('muted', L('已停止重试', 'Auto-retry paused'))
            : (retryCd ? span('muted tabular', retryCd) : null)),
        hRec?.error ? h('span', { style: 'font-size:12px;word-break:break-word' }, hRec.error) : null),
      h('div', { class: 'row', style: 'gap:6px;flex-shrink:0' },
        !retryPaused ? btn(L('停止重试', 'Stop retry'), {
          cls: 'sm ghost',
          busyKey: `pause-host:${hid}`,
          title: L(`停止自动重试主机 ${hostDisplayName(hid, s)}`, `Pause automatic retries for host ${hostDisplayName(hid, s)}`),
          onclick: () => pauseHostRetryApi(hid),
        }) : null,
        btn(L('重连', 'Retry'), {
          cls: 'sm',
          busyKey: `probe-host:${hid}`,
          title: retryPaused
            ? L(`恢复并重新连接主机 ${hostDisplayName(hid, s)}`, `Resume and reconnect host ${hostDisplayName(hid, s)}`)
            : L(`立即重新探测主机 ${hostDisplayName(hid, s)}`, `Probe and reconnect host ${hostDisplayName(hid, s)} now`),
          onclick: () => probeHostApi(hid),
        }))) : null,
    drawerMetricsCard(s.metrics, s),
    (s.agent === 'codex' && !s.custom_agent) ? renderCodexDoctorStrip(hid) : null,
    kvGrid([
      [L('所属主机', 'Host'), h('span', { class: 'row', style: 'gap:6px' },
        h('strong', null, hostDisplayName(hid, s)),
        remote && hid !== hostDisplayName(hid, s) ? h('code', null, hid) : null,
        remote ? span('tag', hKind === 'ssh' ? 'SSH' : 'Peer') : null,
        remote ? span(`tag ${hStatus === 'online' ? 'soft-green' : hStatus === 'offline' ? 'soft-red' : 'soft-amber'}`, hostStatusLabel(hStatus)) : null,
        rttPill(hostLatencyInfo(hid, hRec)),
        remote && hStatus !== 'offline' ? syncPill(hRec?.sync_ms) : null,
        hUnhealthy ? btn(L('重连', 'Retry'), { cls: 'xs', busyKey: `probe-host:${hid}`, onclick: () => probeHostApi(hid) }) : null)],
      [L('复用器', 'Multiplexer'), span(muxKindOf(s) === 'zellij' ? 'tag mux-zj' : 'tag', muxKindOf(s))],
      [L('会话 ID', 'Session ID'), h('code', null, s.session_id)],
      s.rollover_from ? [L('前序会话', 'Predecessor'), (() => {
        const pred = S.sessions.get(s.rollover_from);
        return h('button', {
          type: 'button',
          class: 'btn ghost xs mono',
          onclick: () => { UI.outputMode = 'reading'; closeDrawer(); APP.openSession(s.rollover_from); },
        }, `↩ ${pred ? sessionLabel(pred) : s.rollover_from.slice(0, 14)}`);
      })()] : null,
      s.rollover_to ? [L('接力后继会话', 'Successor'), (() => {
        const head = resolveRolloverChainHead(s);
        const tid = head.targetId || s.rollover_to;
        const succ = head.targetSession || S.sessions.get(tid);
        return h('button', {
          type: 'button',
          class: 'btn ghost xs mono',
          onclick: () => { closeDrawer(); APP.openSession(tid); },
        }, `↪ ${succ ? sessionLabel(succ) : tid.slice(0, 14)}${head.hops > 1 ? ` (${head.hops})` : ''}`);
      })()] : null,
      s.resume_id ? [L('恢复 ID', 'Resume ID'), h('code', null, s.resume_id)] : null,
      s.state === 'suspended' && s.suspended_at_ms ? [L('休眠时间', 'Suspended at'), ago(s.suspended_at_ms)] : null,
      [L('窗口标识', 'Window label'), s.tmux_label ? h('code', null, s.tmux_label) : null],
      [L('Agent / 模型', 'Agent / Model'), h('div', { class: 'row', style: 'flex-wrap:wrap;gap:6px' },
        agentTag(s),
        modelTag(sessionModelDisplay(s).label || modelBaseOf(s.model, s.effort) || s.model),
        (s.agent === 'codex' && s.service_tier && s.service_tier !== 'default') ? span('tag mono', s.service_tier === 'ultrafast' ? 'Ultrafast' : 'Fast') : null)],
      s.agy_orchestrator ? [L('Orchestrator 配置', 'Orchestrator Pair'), h('div', { class: 'stack-xs' },
        h('div', { class: 'row', style: 'gap:6px;flex-wrap:wrap' }, span('tag', L('思考', 'Planner')), span('mono', s.agy_orchestrator.planner_label || `${s.agy_orchestrator.planner_model}${s.agy_orchestrator.planner_effort ? ` · ${s.agy_orchestrator.planner_effort}` : ''}`)),
        h('div', { class: 'row', style: 'gap:6px;flex-wrap:wrap' }, span('tag', L('执行', 'Executor')), span('mono', s.agy_orchestrator.executor_label || `${s.agy_orchestrator.executor_model}${s.agy_orchestrator.executor_effort ? ` · ${s.agy_orchestrator.executor_effort}` : ''}`)))] : null,
      [L('思考强度', 'Reasoning effort'), s.effort ? span('tag mono', s.effort) : span('muted', '—')],
      [L('状态', 'State'), statusInd(s.state, L(`${stateText(s.state)}（持续 ${dur(Date.now() - (s.state_since_ms || Date.now()))}）`, `${stateText(s.state)} (${dur(Date.now() - (s.state_since_ms || Date.now()))})`))],
      s.last_error ? [L('最近错误', 'Last error'), span('mono', s.last_error)] : null,
      s.recovery ? [L('自动容错', 'Auto-recovery'), recoveryStatusRow(s.recovery)] : null,
      [L('来源', 'Discovery'), s.discovered_only ? span('tag legacy', L('终端扫描发现', 'Terminal scan')) : span('tag soft-green', L('Hook 实时直连', 'Live hook'))],
      [L('终端位置', 'Terminal target'), s.tmux_target ? h('code', null, `${s.tmux_target} (${paneDisplayId(s) || '—'})`) : h('code', null, paneDisplayId(s) || '—')],
      [L('工作目录', 'Working dir'), h('code', null, s.cwd || '—')],
      [L('Git 根目录', 'Git root'), h('code', null, s.git_root || '—')],
      [L('最近活动', 'Last activity'), ago(s.last_event_ms)],
    ].filter(Boolean)),
    drawerSessionSyncSection(s, hRec),
    h('div', { class: 'stack-xs' },
      h('div', { class: 'sec-h' }, L(`子会话 / Swarm（${subs.length || s.subagent_count || 0}）`, `Subagents / Swarm (${subs.length || s.subagent_count || 0})`)),
      subs.length ? subs.map((c) => h('button', {
        type: 'button',
        class: 'callout row sub-drawer-btn',
        style: 'justify-content:space-between',
        onclick: () => { closeDrawer(); APP.openSession(c.session_id); },
      },
      h('div', { class: 'row' }, statusInd(c.state), agentTag(c.agent), h('code', null, subagentDisplayName(c))),
      span('muted trunc', c.last_message || L('点击查看对话 →', 'Open transcript →'))))
        : h('div', { class: 'muted', style: 'font-size:13px' }, s.subagent_count ? L(`累计 ${s.subagent_count} 个子会话（当前活跃 ${s.active_subagents || 0}）`, `${s.subagent_count} total subagents (${s.active_subagents || 0} active)`) : L('暂无嵌套子会话', 'No nested subagents yet'))),
    h('div', { class: 'stack-xs' },
      h('div', { class: 'sec-h' }, L('Handoff 交接记录', 'Handoff History')),
      !ho || ho.state === 'loading' ? skeleton(2)
        : ho.state === 'err' ? errorBanner(L(`加载交接失败：${ho.err}`, `Failed to load handoffs: ${ho.err}`), L('重试', 'Retry'), () => loadHandoffs(s.session_id))
        : ho.items.length ? ho.items.map((x) => h('div', { class: 'callout stack-xs' },
          h('div', { class: 'row' }, span('tag', x.intent), span('tag', x.status), h('code', null, x.id), span('muted tabular', clock(x.created_ms))),
          h('div', { style: 'font-weight:500' }, x.summary)))
        : h('div', { class: 'muted', style: 'font-size:13px' }, L('暂无 Handoff 交接记录', 'No handoff records yet'))),
    evs.length ? h('div', { class: 'stack-xs' },
      h('div', { class: 'sec-h' }, L(`近期实时事件（${evs.length}）`, `Recent Events (${evs.length})`)),
      evs.map((e) => h('div', { class: 'row', style: 'font-size:12.5px' }, span('mono dim', clock(e.ts_ms)), span('tag', e.kind), span('muted trunc grow', e.detail?.error || e.detail?.tool_summary || e.detail?.last_message || e.native_event || '')))) : null,
    h('details', { 'data-k': 'raw-sess-json' }, h('summary', null, L('查看原始 Session JSON', 'Raw Session JSON')), h('pre', { class: 'code-block' }, JSON.stringify(s, null, 2))));
}

function drawerArtifact(id) {
  const a = artifact(id);
  if (a.state === 'loading') return skeleton(6);
  if (a.state === 'err') return errorBanner(L(`工件加载失败：${a.err}`, `Failed to load artifact: ${a.err}`), L('重试', 'Retry'), () => { S.artifacts.delete(id); APP.schedule(); });
  const d = a.data || {};
  const hd = d.header || {};
  let content;
  if (d.kind === 'plan') {
    content = h('div', { class: 'stack' },
      kvGrid([[L('目标', 'Goal'), d.goal], [L('原生策略', 'Native strategy'), d.native_strategy ? span('tag soft-plum', d.native_strategy) : null]]),
      h('div', null, h('div', { class: 'sec-h' }, L('设计方案', 'Design')), mdProse(d.design_md)),
      h('div', null, h('div', { class: 'sec-h' }, L(`任务列表（${(d.tasks || []).length}）`, `Tasks (${(d.tasks || []).length})`)), plainList((d.tasks || []).map((t) => `${t.title}${t.files?.length ? ` (${t.files.join(', ')})` : ''}`))),
      h('div', null, h('div', { class: 'sec-h' }, L('验收标准', 'Acceptance Criteria')), plainList(d.acceptance)),
      h('div', null, h('div', { class: 'sec-h' }, L('测试计划', 'Test Plan')), plainList(d.test_plan)),
      d.risks?.length ? h('div', null, h('div', { class: 'sec-h' }, L('风险点', 'Risks')), plainList(d.risks)) : null);
  } else if (d.kind === 'triage') {
    content = h('div', { class: 'stack' },
      kvGrid([[L('故障现象', 'Symptom'), d.symptom], [L('快筛耗时', 'Triage duration'), d.elapsed_secs != null ? dur(d.elapsed_secs * 1000) : null]]),
      ...(d.hypotheses || []).map((hy, i) => h('div', { class: 'hyp-card' },
        h('div', { class: 'row', style: 'justify-content:space-between' }, span('tag soft-amber', L(`假设 #${i + 1} · 未证实`, `Hypothesis #${i + 1} · Unconfirmed`)), span('tabular muted', pct(hy.confidence))),
        h('div', { style: 'font-weight:600' }, hy.claim),
        evBlocks(hy.evidence_refs),
        kvGrid([[L('确认方法', 'How to verify'), hy.how_to_confirm]]))),
      d.mitigation ? h('div', { class: 'mitig-box' }, h('div', { class: 'sec-h' }, L('临时止血方案', 'Temporary Mitigation')), renderMarkdown(d.mitigation)) : null,
      d.probes?.length ? h('div', null, h('div', { class: 'sec-h' }, L('建议检查命令', 'Suggested Probes')), plainList(d.probes)) : null);
  } else if (d.kind === 'rca') {
    const rc = d.root_cause || {};
    const testCard = (lbl, t) => (t ? h('div', { class: 'callout stack-xs' },
      h('div', { class: 'row', style: 'justify-content:space-between' }, h('strong', null, lbl), statusInd(t.outcome)),
      h('code', null, `$ ${t.cmd}`),
      t.output_tail ? h('pre', { class: 'code-block' }, t.output_tail) : null) : null);
    content = h('div', { class: 'stack' },
      h('div', null, h('div', { class: 'sec-h' }, L('已验证根因', 'Verified Root Cause')), renderMarkdown(rc.claim || '—')),
      rc.trigger_path?.length ? h('div', null, h('div', { class: 'sec-h' }, L('触发路径', 'Trigger Path')), codeRefList(rc.trigger_path)) : null,
      rc.evidence?.length ? h('div', null, h('div', { class: 'sec-h' }, L('证据链', 'Evidence')), evBlocks(rc.evidence)) : null,
      testCard(L('修复前复现', 'Repro Before Fix'), d.repro_before),
      d.fix ? kvGrid([[L('修复分支', 'Fix branch'), h('code', null, d.fix.branch)], ['Commit', d.fix.commit ? h('code', null, short(d.fix.commit, 10)) : null], [L('修改文件', 'Files changed'), d.fix.files?.join(', ')]]) : null,
      testCard(L('修复后验证', 'Verification After Fix'), d.verification_after),
      d.ruled_out?.length ? h('div', null, h('div', { class: 'sec-h' }, L('已排除假设', 'Ruled-out Hypotheses')), d.ruled_out.map((r) => h('div', { class: 'callout' }, h('s', null, r.hypothesis), evBlocks(r.evidence)))) : null);
  } else if (d.kind === 'report') {
    content = h('div', { class: 'stack' }, mdProse(d.summary_md),
      d.changes?.length ? h('div', null, h('div', { class: 'sec-h' }, L('变更摘要', 'Changes')), plainList(d.changes)) : null,
      d.decisions?.length ? h('div', null, h('div', { class: 'sec-h' }, L('关键决策', 'Decisions')), plainList(d.decisions)) : null,
      d.follow_ups?.length ? h('div', null, h('div', { class: 'sec-h' }, L('后续跟进', 'Follow-ups')), plainList(d.follow_ups)) : null);
  } else {
    content = h('pre', { class: 'code-block' }, JSON.stringify(d, null, 2));
  }
  return h('div', { class: 'stack' },
    h('div', { class: 'row' }, span('tag', d.kind || 'artifact'), hd.author ? [agentTag(hd.author.agent), modelTag(hd.author.model)] : null, hd.commit ? span('mono muted', `@${short(hd.commit, 8)}`) : null),
    content,
    h('details', { 'data-k': 'raw-art-json' }, h('summary', null, L('查看原始 Artifact JSON', 'Raw Artifact JSON')), h('pre', { class: 'code-block' }, JSON.stringify(d, null, 2))));
}

function drawerFinding(rev, af, dropped) {
  const f = af.finding;
  const g2 = g2Of(af);
  const g3 = g3Of(af);
  const nk = `dfn:${rev.id}:${f.id}`;
  const note = () => draft(nk).trim() || undefined;
  const post = (verb, payload, okMsg) => act(`df:${verb}:${f.id}`, async () => {
    await api('POST', `/api/reviews/${enc(rev.id)}/findings/${enc(f.id)}/${verb}`, payload);
    await refreshReview(rev.id);
  }, okMsg);
  const dgKey = `dfdg:${rev.id}:${f.id}`;
  const dgSel = selectField(dgKey, SEVERITIES.slice(1).map((x) => [x, x]), 'minor', { class: 'inp sm' });
  return h('div', { class: 'stack' },
    dropped ? h('div', { class: 'callout warn' }, L(`该条目已被过滤（${dropReasons(af)}），保留在此供审计与申诉。`, `Filtered (${dropReasons(af)}), preserved here for audit and appeal.`)) : null,
    h('div', { class: 'prose', style: 'font-weight:600;font-size:15px' }, f.claim),
    kvGrid([
      [L('严重级别 / 类别', 'Severity / Category'), h('div', { class: 'row' }, span(`tag ${sevTagCls(effSev(af))}`, effSev(af)), span('tag', f.category), span('tabular muted', L(`置信度 ${pct(f.confidence)}`, `Confidence ${pct(f.confidence)}`)))],
      [L('代码位置', 'Location'), h('code', null, `${f.location?.file}:${f.location?.line_start}-${f.location?.line_end}${f.location?.symbol ? ` · ${f.location.symbol}` : ''}`)],
      [L('验证方式', 'Verification'), span('tag', f.verification_method)],
      [L('前置条件', 'Preconditions'), f.preconditions],
      [L('可观察影响', 'Observable impact'), f.observable_impact || span('muted', L('未提供', 'Not provided'))],
      [L('触发路径', 'Trigger path'), codeRefList(f.trigger_path) || span('muted', L('未提供', 'Not provided'))],
      [L('已检查 Guard', 'Checked guards'), codeRefList(f.checked_guards) || span('muted', L('未提供', 'Not provided'))],
      [L('修复建议', 'Suggested fix'), f.suggested_fix],
    ]),
    h('div', null, h('div', { class: 'sec-h' }, L('G2 证据核实', 'G2 Evidence Verification')), g2 ? statusInd(g2, `G2 ${g2}`, true) : null, evBlocks(f.evidence)),
    af.falsifier ? h('div', { class: 'callout stack-xs' },
      h('div', { class: 'row' }, h('strong', null, L('G3 Falsifier 裁决', 'G3 Falsifier Verdict')), statusInd(g3 || 'pending_falsifier', g3)),
      renderMarkdown(af.falsifier.rationale),
      af.falsifier.counter_evidence?.length ? h('div', null, h('div', { class: 'sec-h' }, L('反证代码', 'Counter-evidence')), evBlocks(af.falsifier.counter_evidence)) : null) : null,
    h('div', { class: 'stack-sm', style: 'border-top:1px solid var(--border);padding-top:14px' },
      field(nk, { class: 'inp sm', placeholder: L('添加反馈或裁决备注（可选）…', 'Optional feedback or verdict note…') }),
      h('div', { class: 'row' },
        btn(L('标记有效', 'Mark Valid'), { cls: 'sm', onclick: () => post('feedback', { label: 'valid', note: note() }, L('已标记有效', 'Marked valid')) }),
        btn(L('标记误报', 'Mark False Positive'), { cls: 'sm', onclick: () => post('feedback', { label: 'false_positive', note: note() }, L('已标记误报', 'Marked false positive')) }),
        btn(L('暂不修复', "Won't Fix"), { cls: 'ghost sm', onclick: () => post('feedback', { label: 'wontfix', note: note() }, L('已标记暂不修复', "Marked won't fix")) })),
      (g3 === 'needs_human' || dropped) ? h('div', { class: 'row' },
        btn(dropped ? L('申诉恢复为 confirmed', 'Reinstate as confirmed') : L('人工确认 confirmed', 'Confirm finding'), { cls: 'primary sm', onclick: () => post('verdict', { verdict: 'confirmed', note: note() }, L('已确认 confirmed', 'Confirmed')) }),
        !dropped ? [dgSel, btn(L('降级', 'Downgrade'), { cls: 'sm', onclick: () => post('verdict', { verdict: 'downgraded', to: draft(dgKey, 'minor'), note: note() }, L('已降级', 'Downgraded')) }),
          btn(L('证伪 disproved', 'Mark disproved'), { cls: 'danger sm', onclick: () => post('verdict', { verdict: 'disproved', note: note() }, L('已标记 disproved', 'Marked disproved')) })] : null) : null));
}

function drawerPipeline(p) {
  return h('div', { class: 'stack' },
    kvGrid([
      ['Pipeline ID', h('code', null, p.id)],
      [L('类型', 'Playbook'), p.playbook === 'debug' ? L('两速查错', 'Two-Speed Debug') : L('功能协作', 'Feature Pipeline')],
      [L('状态', 'Status'), statusInd(p.status)],
      [L('项目路径', 'Project root'), h('code', null, p.project?.root || '—')],
      ['Worktree', typeof p.project?.worktree === 'string' ? p.project.worktree : 'auto'],
      [L('发起渠道', 'Source'), p.source?.via || '—'],
      [L('原始话术', 'Utterance'), p.source?.utterance || '—'],
      [L('创建时间', 'Created'), p.created_ms ? new Date(p.created_ms).toLocaleString(localeTag(), { hour12: false }) : '—'],
    ]),
    h('details', { 'data-k': 'raw-pipe-json' }, h('summary', null, L('查看原始 Pipeline JSON', 'Raw Pipeline JSON')), h('pre', { class: 'code-block' }, JSON.stringify(p, null, 2))));
}

function drawerPaste(sid, att) {
  if (att.kind === 'image') {
    return h('div', { class: 'stack-sm' },
      h('div', { class: 'drawer-controls' },
        att.path ? btn(L('复制图片路径', 'Copy image path'), { cls: 'sm', onclick: (e) => copyText(att.path, e.currentTarget) }) : null,
        btn(L('移除图片', 'Remove image'), { cls: 'ghost sm danger', onclick: () => { removeAttachment(sid, att.id); closeDrawer(); } })),
      att.previewUrl ? h('div', { class: 'drawer-img-wrap' }, h('img', { class: 'drawer-img', src: att.previewUrl, alt: att.title })) : skeleton(4),
      att.path ? kvGrid([
        att.token ? [L('内联占位符', 'Inline token'), h('code', null, att.token)] : null,
        [L('服务端路径', 'Server path'), h('code', null, att.path)],
        [L('大小', 'Size'), fmtBytes(att.bytes)],
      ].filter(Boolean)) : null);
  }
  return h('div', { class: 'stack-sm' },
    h('div', { class: 'drawer-controls' },
      btn(L('复制全文', 'Copy all'), { cls: 'sm', onclick: (e) => copyText(att.content, e.currentTarget) }),
      btn(L('转入输入框', 'Expand inline'), { cls: 'sm', onclick: () => { expandAttachmentToInput(sid, att.id); closeDrawer(); } }),
      btn(L('移除附件', 'Remove attachment'), { cls: 'ghost sm danger', onclick: () => { removeAttachment(sid, att.id); closeDrawer(); } })),
    h('pre', { class: 'code-block', style: 'max-height:none' }, att.content));
}

let lastModalKey = null;
let lastModalCoreSig = '';
let lastModalListSig = '';

function attachModalAutoGrow(ta) {
  if (!ta) return ta;
  ta.classList.add('modal-autogrow-ta');
  const grow = () => {
    if (!ta.isConnected) return;
    const isMob = window.innerWidth <= 768;
    const kbOpen = document.documentElement.classList.contains('kb-open');
    const vvH = window.visualViewport?.height || window.innerHeight || 800;
    const minH = isMob ? 76 : 80;
    const maxH = kbOpen
      ? Math.min(136, Math.max(84, Math.floor(vvH * 0.28)))
      : (isMob ? 180 : 240);
    const atEnd = ta.selectionStart != null && ta.selectionStart === ta.value.length && ta.selectionEnd === ta.value.length;
    if (ta.offsetHeight >= maxH - 1 && ta.scrollHeight > maxH + 2) {
      ta.style.height = `${maxH}px`;
      if (atEnd) ta.scrollTop = ta.scrollHeight;
      return;
    }
    const prevTop = ta.scrollTop;
    ta.style.height = 'auto';
    const nextH = Math.min(maxH, Math.max(minH, ta.scrollHeight));
    ta.style.height = `${nextH}px`;
    if (atEnd && ta.scrollHeight > ta.clientHeight) {
      ta.scrollTop = ta.scrollHeight;
    } else if (prevTop > 0) {
      ta.scrollTop = prevTop;
    }
  };
  ta._autoGrow = grow;
  ta.addEventListener('input', () => {
    grow();
    APP.ensureOverlayFieldVisible?.(ta);
  });
  if (typeof requestAnimationFrame === 'function') requestAnimationFrame(grow);
  return ta;
}

export function renderModal() {
  const d = $('#modal');
  const want = S.authNeeded ? 'auth' : UI.modal;
  if (!want) {
    clearMigratePollTimer();
    stopPairCountdownTimer();
    abortRolloverRefine();
    lastModalKey = null;
    lastModalCoreSig = '';
    lastModalListSig = '';
    if (d.open) d.close();
    return;
  }
  if (want !== 'migrate') clearMigratePollTimer();
  if (want !== 'mobile-pair') stopPairCountdownTimer();
  if (want !== 'rollover') abortRolloverRefine();
  const wasOpen = Boolean(d.open);
  if (!wasOpen) {
    lastModalKey = null;
    lastModalCoreSig = '';
    lastModalListSig = '';
    d.showModal();
  }
  if (want === 'auth') {
    const sig = computeAuthModalSig();
    if (wasOpen && lastModalKey === 'auth' && lastModalCoreSig === sig) return;
    lastModalKey = 'auth';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(authPairModalBody());
  } else if (want === 'mobile-pair') {
    const sig = computePairModalSig();
    if (wasOpen && lastModalKey === 'mobile-pair' && lastModalCoreSig === sig) return;
    lastModalKey = 'mobile-pair';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(pairModalBody(closeModal));
  } else if (want === 'spawn') {
    const ctx = buildSpawnModalContext();
    if (!wasOpen || lastModalKey !== 'spawn' || !spawnCtrl?.root?.isConnected) {
      lastModalKey = 'spawn';
      lastModalCoreSig = '';
      lastModalListSig = '';
      spawnCtrl = createSpawnModalView();
      d.replaceChildren(spawnCtrl.root);
    }
    spawnCtrl.patch(ctx);
  } else if (want === 'settings') {
    const sig = computeSettingsModalSig();
    if (wasOpen && lastModalKey === 'settings' && lastModalCoreSig === sig) return;
    lastModalKey = 'settings';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(settingsModalBody());
  } else if (want === 'rename-host') {
    const hid = UI.renameHostId || 'local';
    const sig = `rename-host|${getLang()}|${hid}|${hostDisplayName(hid)}|${UI.busy.has(`rename-host:${hid}`) ? 1 : 0}`;
    if (wasOpen && lastModalKey === 'rename-host' && lastModalCoreSig === sig) return;
    lastModalKey = 'rename-host';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(renameHostModalBody());
  } else if (want === 'machine') {
    const sig = computeMachineModalSig();
    if (wasOpen && lastModalKey === 'machine' && lastModalCoreSig === sig) return;
    lastModalKey = 'machine';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(machineModalBody());
  } else if (want === 'backup') {
    const hid = UI.backupHostId || 'local';
    const sig = computeBackupModalSig(hid);
    if (wasOpen && lastModalKey === 'backup' && lastModalCoreSig === sig) return;
    lastModalKey = 'backup';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(backupModalBody());
  } else if (want === 'close-session') {
    const sid = UI.closeSessionId || '';
    const s = sid ? S.sessions.get(sid) : null;
    const siblingsSig = s ? siblingSplitPanesOf(s).map((x) => `${x.session_id}:${x.tmux_target || ''}`).join(',') : '';
    const sig = `close-session|${getLang()}|${sid}|${s?.state || ''}|${s?.pane || ''}|${canCloseSessionWindow(s) ? 1 : 0}|${siblingsSig}|${UI.busy.has(`close-session:${sid}`) ? 1 : 0}|${UI.busy.has(`suspend:${sid}`) ? 1 : 0}`;
    if (wasOpen && lastModalKey === 'close-session' && lastModalCoreSig === sig) return;
    lastModalKey = 'close-session';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(closeSessionModalBody());
  } else if (want === 'suspend-fresh') {
    const sid = UI.suspendFreshSessionId || '';
    const s = sid ? S.sessions.get(sid) : null;
    const sig = `suspend-fresh|${getLang()}|${sid}|${s?.state || ''}|${s?.pane || ''}|${canSuspendSession(s) ? 1 : 0}|${UI.busy.has(`suspend:${sid}`) ? 1 : 0}`;
    if (wasOpen && lastModalKey === 'suspend-fresh' && lastModalCoreSig === sig) return;
    lastModalKey = 'suspend-fresh';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(suspendFreshModalBody());
  } else if (want === 'usage') {
    const tab = UI.usageTab === 'quota' ? 'quota' : 'tokens';
    const hid = S.quotaHost || 'local';
    const qSnap = S.quotaByHost.get(hid);
    const qAgentsSig = qSnap
      ? `loaded:${(qSnap.agents || []).map((a) => `${a?.agent || ''}:${a?.status || ''}:${a?.cached ? 1 : 0}:${a?.fetched_at_ms || 0}:${a?.details?.reset_credits?.available_count ?? ''}`).join(',')}`
      : 'empty';
    const resetConfirmSig = UI.quotaResetConfirm
      ? `${UI.quotaResetConfirm.hostId}:${UI.quotaResetConfirm.creditId || '__next__'}`
      : '';
    const rawByAgent = S.usage?.by_agent_range;
    const byAgentSig = (rawByAgent && typeof rawByAgent === 'object' && !Array.isArray(rawByAgent))
      ? Object.entries(rawByAgent)
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([ag, tot]) => `${ag}:${tot?.total_tokens ?? ''}:${tot?.cache_read_tokens ?? ''}`)
        .join(',')
      : '';
    const sig = tab === 'quota'
      ? `usage|quota|${getLang()}|${hid}|${UI.quotaDisplayMode || 'auto'}|${qSnap?.updated_ms || 0}|${qAgentsSig}|${S.quotaErrByHost.get(hid) || ''}|${[...S.quotaLoading].sort().join(',')}|${S.hosts.size}|${resetConfirmSig}|${UI.quotaResetBusyKey || ''}`
      : `usage|tokens|${getLang()}|${S.usageDays || 14}|${S.usageState}|${S.usageErr || ''}|${S.usageSelDate || ''}|${S.usage?.updated_ms || 0}|${S.usage?.daily?.length || 0}|${S.usage?.today?.total_tokens ?? ''}|${S.usage?.today?.cache_read_tokens ?? ''}|${S.usage?.range_totals?.total_tokens ?? ''}|${S.usage?.range_totals?.cache_read_tokens ?? ''}|${byAgentSig}`;
    if (wasOpen && lastModalKey === 'usage' && lastModalCoreSig === sig) return;
    lastModalKey = 'usage';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    if (tab === 'quota') {
      if (!S.quotaByHost.has(hid) && !S.quotaLoading.has(`${hid}:all`) && !S.quotaErrByHost.has(hid)) {
        loadQuotaCache(hid);
      }
    } else if (S.usageState === 'idle') {
      loadUsage(S.usageDays);
    }
    d.replaceChildren(usageModalBody());
  } else if (want === 'migrate') {
    const job = UI.migrateJobId ? S.migrations.get(UI.migrateJobId) : null;
    syncMigratePollTimer(job);
    const sig = computeMigrateModalSig();
    if (wasOpen && lastModalKey === 'migrate' && lastModalCoreSig === sig) return;
    lastModalKey = 'migrate';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(migrateModalBody());
  } else if (
    want === 'memory-edit'
    || want === 'memory-import'
    || want === 'memory-guide'
    || want === 'memory-pull-remote'
    || want === 'memory-export-block'
  ) {
    const sig = computeMemoryModalSig(want);
    if (wasOpen && lastModalKey === want && lastModalCoreSig === sig) return;
    lastModalKey = want;
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(memoryModalBody(want));
  } else if (want === 'skill-sync') {
    const sig = computeSkillModalSig();
    if (wasOpen && lastModalKey === 'skill-sync' && lastModalCoreSig === sig) return;
    lastModalKey = 'skill-sync';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(skillModalBody());
  } else if (want === 'cleanup') {
    const sig = computeCleanupModalSig();
    if (wasOpen && lastModalKey === 'cleanup' && lastModalCoreSig === sig) return;
    lastModalKey = 'cleanup';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(cleanupModalBody());
  } else if (want === 'rewind') {
    const sig = computeRewindModalSig();
    if (wasOpen && lastModalKey === 'rewind' && lastModalCoreSig === sig) return;
    lastModalKey = 'rewind';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(rewindModalBody());
  } else if (want === 'model-switch') {
    const sig = computeModelSwitchModalSig();
    if (wasOpen && lastModalKey === 'model-switch' && lastModalCoreSig === sig) return;
    lastModalKey = 'model-switch';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(modelSwitchModalBody());
  } else if (want === 'rollover') {
    const sig = computeRolloverModalSig();
    if (wasOpen && lastModalKey === 'rollover' && lastModalCoreSig === sig) return;
    lastModalKey = 'rollover';
    lastModalCoreSig = sig;
    lastModalListSig = '';
    renderRolloverModal(d);
  } else {
    const pv = UI.parsePreviews[`modal:${want}`];
    const sig = `${want}|${getLang()}|${UI.autoConfirm ? 1 : 0}|${UI.busy.has(`mcreate:${want}`) ? 1 : 0}|${JSON.stringify(pv?.data?.resolved || null)}`;
    if (wasOpen && lastModalKey === want && lastModalCoreSig === sig) return;
    lastModalKey = want;
    lastModalCoreSig = sig;
    lastModalListSig = '';
    d.replaceChildren(pipelineModalBody(want));
  }
}

function usageKpiCard(title, totals) {
  const tot = isFin(totals?.total_tokens) ? totals.total_tokens : 0;
  const inp = isFin(totals?.input_tokens) ? totals.input_tokens : 0;
  const out = isFin(totals?.output_tokens) ? totals.output_tokens : 0;
  const cache = isFin(totals?.cache_read_tokens) ? totals.cache_read_tokens : 0;
  const hit = cache > 0 ? cacheHitRate(inp, cache) : null;
  const hitTone = hit != null ? cacheHitTone(hit) : '';
  return h('div', { class: 'usage-kpi-card' },
    h('div', { class: 'usage-kpi-head' },
      h('span', { class: 'usage-kpi-lbl' }, title),
      hit != null
        ? h('span', {
          class: `usage-hit-pill is-${hitTone}`,
          title: L(`缓存命中率：${fmtTokens(cache)} / ${fmtTokens(inp)}`, `Cache hit rate: ${fmtTokens(cache)} / ${fmtTokens(inp)}`),
        }, L(`命中率 ${fmtHitRate(hit)}`, `${fmtHitRate(hit)} hit`))
        : null),
    h('div', { class: 'usage-kpi-val' }, `${fmtTokens(tot)}`),
    h('div', { class: 'usage-kpi-sub' }, L(`输入 ${fmtTokens(inp)} · 输出 ${fmtTokens(out)}`, `In ${fmtTokens(inp)} · Out ${fmtTokens(out)}`)),
    cache > 0 ? h('div', { class: 'usage-kpi-sub' }, L(`缓存命中 ${fmtTokens(cache)}`, `Cache read ${fmtTokens(cache)}`)) : null);
}

function fmtQuotaReset(resetAtMs) {
  if (!isFin(resetAtMs) || resetAtMs <= 0) return '';
  const diff = resetAtMs - Date.now();
  const stamp = muteUntilLabel(resetAtMs);
  if (diff <= 60_000) {
    return L(`即将重置 (${stamp})`, `Resetting soon (${stamp})`);
  }
  const totalMins = Math.floor(diff / 60_000);
  const days = Math.floor(totalMins / (60 * 24));
  const hours = Math.floor((totalMins % (60 * 24)) / 60);
  const mins = totalMins % 60;
  let rel = '';
  if (days > 0) {
    rel = hours > 0 ? L(`${days}天${hours}小时`, `${days}d ${hours}h`) : L(`${days}天`, `${days}d`);
  } else if (hours > 0) {
    rel = mins > 0 ? L(`${hours}小时${mins}分`, `${hours}h ${mins}m`) : L(`${hours}小时`, `${hours}h`);
  } else {
    rel = L(`${Math.max(1, mins)}分钟`, `${Math.max(1, mins)}m`);
  }
  return L(`${rel}后重置 · ${stamp}`, `Resets in ${rel} · ${stamp}`);
}

function fmtCreditsVal(v) {
  if (!isFin(v)) return '0';
  return Math.abs(v - Math.round(v)) < 0.05 ? String(Math.round(v)) : v.toFixed(1);
}

function fmtCurrencyAmt(v, unit = 'CNY') {
  const num = isFin(v) ? v : 0;
  const u = String(unit || '').trim().toUpperCase();
  if (u === 'CNY' || u === 'RMB') return `¥${num.toFixed(2)}`;
  if (u === 'USD') return `$${num.toFixed(2)}`;
  return `${num.toFixed(2)}${u ? ` ${u}` : ''}`;
}

function fmtQuotaCreditsPillText(credits) {
  const lbl = credits?.label || 'Credits';
  const unit = String(credits?.unit || '').trim().toUpperCase();
  if (unit === 'CNY' || unit === 'RMB' || unit === 'USD') {
    return `${lbl}: ${fmtCurrencyAmt(credits.remaining, unit)}`;
  }
  return `${lbl}: ${fmtCreditsVal(credits?.remaining)}`;
}

function fmtCodexDurationSec(rawSec) {
  const s = Number(rawSec);
  if (!Number.isFinite(s) || s <= 0) return '0s';
  if (s < 60) return `${Math.round(s)}s`;
  const mins = Math.floor(s / 60);
  if (mins < 60) return L(`${mins} 分钟`, `${mins}m`);
  const hours = Math.floor(mins / 60);
  const remMins = mins % 60;
  return remMins > 0 ? L(`${hours}h ${remMins}m`, `${hours}h ${remMins}m`) : `${hours}h`;
}

function fmtCodexResetCreditExpiry(expMs) {
  if (!isFin(expMs) || expMs <= 0) return L('长期有效', 'No expiration');
  const stamp = muteUntilLabel(expMs);
  const diff = expMs - Date.now();
  if (diff <= 0) return L(`已过期 (${stamp})`, `Expired (${stamp})`);
  const days = Math.floor(diff / 86_400_000);
  const hours = Math.floor((diff % 86_400_000) / 3_600_000);
  const rel = days > 0
    ? L(`剩余 ${days}天${hours > 0 ? `${hours}小时` : ''}`, `${days}d${hours > 0 ? ` ${hours}h` : ''} left`)
    : L(`剩余 ${Math.max(1, hours)}小时`, `${Math.max(1, hours)}h left`);
  return `${stamp} · ${rel}`;
}

function resetCreditTypeLabel(rt) {
  if (rt === 'codexRateLimits') return L('Codex 全量限额重置', 'Codex Rate-Limit Reset');
  return rt || L('限额重置', 'Limit Reset');
}

function resetCreditStatusMeta(status) {
  return {
    available: { cls: 'is-ok', label: L('可用', 'Available') },
    redeeming: { cls: 'is-warn', label: L('兑换中', 'Redeeming') },
    redeemed: { cls: 'is-idle', label: L('已使用', 'Redeemed') },
  }[status] || { cls: 'is-idle', label: String(status || 'unknown') };
}

function renderCodexQuotaDetails(rep, hid) {
  const det = rep?.details;
  if (!det || typeof det !== 'object') return null;

  const usage = det.account_usage;
  const usageEl = usage
    ? h('div', { class: 'quota-codex-usage' },
      isFin(usage.lifetime_tokens) ? h('div', { class: 'quota-usage-stat' },
        h('span', { class: 'quota-usage-lbl' }, L('累计用量', 'Lifetime Tokens')),
        h('strong', { class: 'quota-usage-val mono tabular' }, fmtTokens(usage.lifetime_tokens))) : null,
      isFin(usage.peak_daily_tokens) ? h('div', { class: 'quota-usage-stat' },
        h('span', { class: 'quota-usage-lbl' }, L('峰值单日', 'Peak Daily')),
        h('strong', { class: 'quota-usage-val mono tabular' }, fmtTokens(usage.peak_daily_tokens))) : null,
      isFin(usage.longest_streak_days) ? h('div', { class: 'quota-usage-stat' },
        h('span', { class: 'quota-usage-lbl' }, L('最长连续活跃', 'Longest Streak')),
        h('strong', { class: 'quota-usage-val mono tabular' }, L(`${usage.longest_streak_days} 天`, `${usage.longest_streak_days}d`))) : null,
      isFin(usage.longest_running_turn_sec) ? h('div', { class: 'quota-usage-stat' },
        h('span', { class: 'quota-usage-lbl' }, L('最长单轮运行', 'Longest Turn')),
        h('strong', { class: 'quota-usage-val mono tabular' }, fmtCodexDurationSec(usage.longest_running_turn_sec))) : null)
    : null;

  const rc = det.reset_credits;
  const rows = Array.isArray(rc?.credits) ? rc.credits : [];
  const availCount = isFin(rc?.available_count) ? rc.available_count : 0;
  const busyKey = UI.quotaResetBusyKey;
  const confirmTarget = UI.quotaResetConfirm && UI.quotaResetConfirm.hostId === hid ? UI.quotaResetConfirm : null;

  const resetPanel = rc
    ? h('div', { class: 'quota-reset-panel' },
      h('div', { class: 'quota-reset-head' },
        h('div', { class: 'row', style: 'gap:7px;flex-wrap:wrap;min-width:0' },
          h('strong', { class: 'quota-reset-title' }, L('额度重置券', 'Quota Reset Vouchers')),
          span(`quota-status-pill ${availCount > 0 ? 'is-ok' : 'is-idle'}`, L(`可用 ${availCount} 张`, `${availCount} available`)),
          det.ordinary_usage_allowed === false
            ? span('quota-status-pill is-err', L('普通包含额度已耗尽/受限', 'Included usage blocked'))
            : null,
          det.rate_limit_reached_type
            ? span('quota-status-pill is-warn', String(det.rate_limit_reached_type))
            : null),
        availCount > 0
          ? btn(L('使用下一张重置', 'Redeem Next Reset'), {
            cls: 'sm',
            disabled: Boolean(busyKey),
            title: L('调用 Codex 官方 account/rateLimitResetCredit/consume 重置限额', 'Call official Codex account/rateLimitResetCredit/consume'),
            onclick: () => {
              UI.quotaResetConfirm = {
                hostId: hid,
                creditId: null,
                title: L('自动选用下一张可用重置券', 'Next available reset voucher'),
              };
              APP.rerender();
            },
          })
          : null),
      confirmTarget
        ? h('div', { class: 'quota-reset-confirm' },
          h('div', { class: 'stack-xs', style: 'min-width:0;flex:1' },
            h('strong', { style: 'font-size:12.5px' }, L(
              `确认使用重置券：${confirmTarget.title}？`,
              `Redeem reset voucher: ${confirmTarget.title}?`,
            )),
            h('span', { class: 'muted', style: 'font-size:11.5px;line-height:1.45' }, L(
              '仅当当前配额触发限流或部分消耗需要提前回满时才建议兑换；若当前尚未使用限额，官方接口将返回 nothingToReset 且不会误扣。',
              'Redeem to immediately reset Codex rate limits. If limits are currently unused, Codex returns nothingToReset without consuming a card.',
            ))),
          h('div', { class: 'row', style: 'gap:6px;flex-shrink:0' },
            btn(busyKey ? L('提交中…', 'Redeeming…') : L('确认使用', 'Confirm Redeem'), {
              cls: 'sm primary',
              disabled: Boolean(busyKey),
              onclick: () => consumeCodexResetCredit(hid, confirmTarget.creditId),
            }),
            btn(L('取消', 'Cancel'), {
              cls: 'sm ghost',
              disabled: Boolean(busyKey),
              onclick: () => {
                UI.quotaResetConfirm = null;
                APP.rerender();
              },
            })))
        : null,
      rows.length
        ? h('div', { class: 'quota-reset-list' }, rows.map((c, idx) => {
          const stMeta = resetCreditStatusMeta(c.status);
          const granted = isFin(c.granted_at_ms) && c.granted_at_ms > 0 ? muteUntilLabel(c.granted_at_ms) : '—';
          const expiry = fmtCodexResetCreditExpiry(c.expires_at_ms);
          const shortId = c.id.length > 14 ? `…${c.id.slice(-8)}` : c.id;
          const canRedeem = c.status === 'available';
          const labelTitle = c.title || L(`重置券 #${idx + 1}`, `Reset Card #${idx + 1}`);
          return h('div', { class: 'quota-reset-row', 'data-credit-id': c.id },
            h('div', { class: 'quota-reset-row-main' },
              h('div', { class: 'quota-reset-row-top' },
                h('strong', { class: 'quota-reset-card-name' }, labelTitle),
                span(`quota-status-pill ${stMeta.cls}`, stMeta.label),
                c.reset_type ? span('tag soft-slate', resetCreditTypeLabel(c.reset_type)) : null,
                h('code', { class: 'quota-reset-id mono', title: c.id }, shortId)),
              c.description ? h('div', { class: 'quota-reset-desc' }, c.description) : null,
              h('div', { class: 'quota-reset-meta tabular' },
                L(`发放：${granted} · 有效期至：${expiry}`, `Granted: ${granted} · Expires: ${expiry}`))),
            canRedeem
              ? btn(L('使用此券', 'Use Card'), {
                cls: 'sm',
                disabled: Boolean(busyKey),
                onclick: () => {
                  UI.quotaResetConfirm = {
                    hostId: hid,
                    creditId: c.id,
                    title: `${labelTitle} (${shortId})`,
                  };
                  APP.rerender();
                },
              })
              : null);
        }))
        : (availCount > 0
          ? h('div', { class: 'muted', style: 'font-size:12px' }, L(
            `当前共有 ${availCount} 张可用重置券（后端未返回单卡明细），可点击上方「使用下一张重置」。`,
            `${availCount} reset voucher(s) available; click "Redeem Next Reset" above when needed.`,
          ))
          : null))
    : null;

  if (!usageEl && !resetPanel) return null;
  return h('div', { class: 'stack-sm' }, usageEl, resetPanel);
}

function renderDshWalletDetails(rep) {
  const w = rep?.wallet;
  if (!w || typeof w !== 'object') return null;
  const cur = w.currency || rep?.credits?.unit || 'CNY';
  return h('div', { class: 'quota-codex-usage' },
    h('div', { class: 'quota-usage-stat' },
      h('span', { class: 'quota-usage-lbl' }, L('可用总余额', 'Total Balance')),
      h('strong', { class: 'quota-usage-val mono tabular' }, fmtCurrencyAmt(w.total_balance, cur))),
    isFin(w.normal_balance) ? h('div', { class: 'quota-usage-stat' },
      h('span', { class: 'quota-usage-lbl' }, L('充值钱包', 'Topped-up Wallet')),
      h('strong', { class: 'quota-usage-val mono tabular' }, fmtCurrencyAmt(w.normal_balance, cur))) : null,
    isFin(w.bonus_balance) ? h('div', { class: 'quota-usage-stat' },
      h('span', { class: 'quota-usage-lbl' }, L('赠送额度', 'Bonus Wallet')),
      h('strong', { class: 'quota-usage-val mono tabular' }, fmtCurrencyAmt(w.bonus_balance, cur))) : null,
    isFin(w.total_cost) ? h('div', { class: 'quota-usage-stat' },
      h('span', { class: 'quota-usage-lbl' }, L('历史累计消费', 'Total Spent')),
      h('strong', { class: 'quota-usage-val mono tabular' }, fmtCurrencyAmt(w.total_cost, cur))) : null);
}

function quotaSourceLabel(src) {
  return {
    agy_cli: L('本地 agy CLI', 'Local agy CLI'),
    ssh_agy_cli: L('远程 SSH · agy CLI', 'Remote SSH · agy CLI'),
    codex_app_server: L('本地 codex CLI', 'Local codex CLI'),
    ssh_codex_app_server: L('远程 SSH · codex CLI', 'Remote SSH · codex CLI'),
    dsh_account: L('DeepSeek 平台账号', 'DeepSeek Account'),
    dsh_api_key: L('DeepSeek API Key', 'DeepSeek API Key'),
    ssh_dsh_account: L('远程 SSH · DeepSeek 账号', 'Remote SSH · DeepSeek Account'),
    ssh_dsh_api_key: L('远程 SSH · DeepSeek API Key', 'Remote SSH · DeepSeek API Key'),
    peer_daemon: L('Peer Daemon 转发', 'Peer Daemon'),
    stub: L('预留接口', 'Stub'),
  }[src] || String(src || '');
}

function quotaStatusMeta(status) {
  return {
    ok: { cls: 'is-ok', label: L('已获取', 'Live') },
    idle: { cls: 'is-idle', label: L('未查询', 'Not queried') },
    not_configured: { cls: 'is-warn', label: L('账号未就绪', 'Not configured') },
    error: { cls: 'is-err', label: L('查询失败', 'Error') },
    not_implemented: { cls: 'is-stub', label: L('接口已预留', 'Interface Ready') },
  }[status] || { cls: 'is-idle', label: String(status || 'idle') };
}

function isQuotaAgentLoading(hid, agent) {
  return S.quotaLoading.has(`${hid}:all`) || S.quotaLoading.has(`${hid}:${agent}`);
}

function isQuotaHostLoading(hid) {
  return S.quotaLoading.has(`${hid}:all`)
    || [...S.quotaLoading].some((k) => k.startsWith(`${hid}:`));
}

function renderQuotaBucket(b) {
  const rem = isFin(b?.remaining_pct) ? Math.max(0, Math.min(100, b.remaining_pct)) : null;
  const used = isFin(b?.used_pct) ? Math.max(0, Math.min(100, b.used_pct)) : null;
  const tone = rem == null || b?.disabled
    ? 'muted'
    : rem >= 50
      ? 'good'
      : rem >= 20
        ? 'warn'
        : 'low';
  const winTag = b?.window === '5h'
    ? '5h'
    : b?.window === 'weekly'
      ? L('周限额', 'Weekly')
      : String(b?.window || '');
  const resetText = isFin(b?.reset_at_ms) && b.reset_at_ms > 0
    ? fmtQuotaReset(b.reset_at_ms)
    : L('当前窗口尚未触发消耗（满额待用）', 'Window not triggered yet (100% ready)');

  return h('div', { class: 'quota-bucket-row' },
    h('div', { class: 'quota-bucket-head' },
      h('div', { class: 'quota-bucket-title' },
        winTag ? h('span', { class: 'tag soft-slate mono quota-win-tag' }, winTag) : null,
        h('span', { class: 'quota-bucket-name' }, b?.name || b?.id || L('配额窗口', 'Quota Window'))),
      h('div', { class: 'quota-bucket-nums tabular' },
        rem != null
          ? h('strong', { class: `quota-pct is-${tone}` }, L(`剩余 ${rem.toFixed(1)}%`, `${rem.toFixed(1)}% left`))
          : h('span', { class: 'muted' }, '—'),
        used != null
          ? h('span', { class: 'quota-used-sub' }, L(`已用 ${used.toFixed(1)}%`, `${used.toFixed(1)}% used`))
          : null)),
    h('div', {
      class: 'quota-meter-track',
      role: 'progressbar',
      'aria-valuemin': '0',
      'aria-valuemax': '100',
      'aria-valuenow': rem != null ? String(Math.round(rem)) : '0',
    },
    h('div', {
      class: `quota-meter-fill is-${tone}`,
      style: `width:${rem != null ? rem : 0}%`,
    })),
    h('div', { class: 'quota-bucket-reset' }, resetText));
}

function renderQuotaGroup(g) {
  const models = Array.isArray(g?.models) ? g.models : [];
  const buckets = Array.isArray(g?.buckets) ? g.buckets : [];
  return h('div', { class: 'quota-group-card' },
    h('div', { class: 'quota-group-head' },
      h('div', { class: 'quota-group-name' }, g?.name || L('模型配额池', 'Model Pool')),
      models.length
        ? h('div', { class: 'quota-model-chips' },
          models.map((m) => h('span', { class: 'quota-model-chip mono' }, m)))
        : null),
    buckets.length
      ? h('div', { class: 'quota-buckets' }, buckets.map(renderQuotaBucket))
      : h('p', { class: 'muted', style: 'font-size:12px' }, L('暂无细分额度窗口', 'No window buckets reported')));
}

function renderQuotaAgentCard(rep, hid) {
  const ag = String(rep?.agent || '');
  const title = AGENT_DISPLAY[ag] || ag.toUpperCase();
  const stMeta = quotaStatusMeta(rep?.status);
  const busy = isQuotaAgentLoading(hid, ag);
  const credits = rep?.credits;
  const hostName = hostDisplayName(hid);

  let actionEl = null;
  if (rep?.supported) {
    const label = busy
      ? L('查询中…', 'Querying…')
      : rep.status === 'idle'
        ? L('查询额度', 'Query Quota')
        : rep.status === 'ok'
          ? L('刷新', 'Refresh')
          : L('重试', 'Retry');
    actionEl = btn(label, {
      cls: `sm${rep.status === 'idle' ? ' primary' : ''}`,
      disabled: busy,
      onclick: () => refreshQuota(hid, ag),
    });
  }

  let bodyEl;
  if (rep?.status === 'ok') {
    const groups = Array.isArray(rep.groups) ? rep.groups : [];
    bodyEl = h('div', { class: 'stack' },
      busy
        ? h('div', { class: 'quota-refreshing-bar', role: 'status', 'aria-live': 'polite' },
          h('span', { class: 'quota-refresh-dot', 'aria-hidden': 'true' }),
          span(null, ag === 'codex'
            ? L(
              '正在通过 Codex app-server 同步最新实时配额（约需 1–2 秒），下方先展示上次缓存快照…',
              'Syncing live quota via Codex app-server (~1–2s) — showing cached snapshot meanwhile…',
            )
            : ag === 'dsh'
              ? L(
                '正在向 DeepSeek 开放平台只读查询最新账户余额，下方先展示上次缓存快照…',
                'Fetching live DeepSeek wallet balance — showing cached snapshot meanwhile…',
              )
              : L(
                `正在通过 ${title} CLI 同步最新实时配额（约需 4–5 秒），下方先展示上次缓存快照…`,
                `Syncing live quota via ${title} CLI (~4–5s) — showing cached snapshot meanwhile…`,
              )))
        : null,
      rep.plan_note
        ? h('div', { class: 'quota-plan-note' }, rep.plan_note)
        : null,
      groups.length
        ? h('div', { class: 'quota-groups' }, groups.map(renderQuotaGroup))
        : (rep?.wallet ? null : emptyState(L('暂无分组配额数据', 'No quota groups returned'), L('CLI 未返回模型池明细。', 'No model pools were present in the CLI output.'))),
      renderDshWalletDetails(rep),
      renderCodexQuotaDetails(rep, hid));
  } else if (busy && rep?.supported) {
    bodyEl = h('div', { class: 'quota-querying-box', role: 'status', 'aria-live': 'polite' },
      h('div', { class: 'quota-idle-title' }, L(
        `正在实时查询「${hostName}」的 ${title} 账户配额…`,
        `Querying live ${title} quota on "${hostName}"…`,
      )),
      h('div', { class: 'quota-idle-sub' }, ag === 'codex'
        ? L(
          '正在启动只读 Codex app-server 查询账号套餐、限额窗口与 Credits（约需 1–2 秒，查询结果仅缓存在当前进程内存）。',
          'Running read-only Codex app-server query for plan, rate-limit windows, and Credits (~1–2s; cached in process memory only).',
        )
        : ag === 'dsh'
          ? L(
            '正在只读请求 DeepSeek 开放平台钱包与账户接口（基于本地 ~/.dsh/.credentials.yaml 或 DEEPSEEK_API_KEY，消耗 0 Token）。',
            'Querying read-only DeepSeek account wallet & balance endpoints (using local ~/.dsh/.credentials.yaml or DEEPSEEK_API_KEY; 0 token spend).',
          )
          : L(
            `正在启动 ${title} CLI 只读查询 5 小时 / 周限额窗口与 Credits（冷启动约需 4–6 秒，查询结果仅缓存在当前进程内存）。`,
            `Running read-only ${title} CLI query for 5h/weekly windows and Credits (~4–6s cold start; cached in process memory only).`,
          )),
      h('div', { class: 'quota-query-progress', 'aria-hidden': 'true' },
        h('div', { class: 'quota-query-progress-bar' })));
  } else if (rep?.status === 'idle') {
    bodyEl = h('div', { class: 'quota-idle-box' },
      h('div', { class: 'quota-idle-title' }, L(`尚未在「${hostName}」查询 ${title} 额度`, `${title} quota has not been queried on "${hostName}" yet`)),
      h('div', { class: 'quota-idle-sub' }, ag === 'codex'
        ? L(
          '严格按需触发（打开弹窗不发外部请求）。点击「查询额度」将调用只读 `codex app-server` 采集额度窗口、Credits 与重置券，消耗 0 模型额度。',
          'Strictly on-demand (opening this view runs zero external requests). Click "Query Quota" to inspect rate-limit windows, Credits, and reset credits via read-only `codex app-server` with 0 token spend.',
        )
        : ag === 'dsh'
          ? L(
            '严格按需触发（打开弹窗不发外部请求）。点击「查询额度」将读取 DeepSeek Harness 登录态（~/.dsh/.credentials.yaml 或 DEEPSEEK_API_KEY）只读查询账户钱包余额与赠送金，消耗 0 模型额度。',
            'Strictly on-demand (opening this view runs zero external requests). Click "Query Quota" to fetch read-only DeepSeek wallet balance & bonus grants using `~/.dsh/.credentials.yaml` or `DEEPSEEK_API_KEY` with 0 token spend.',
          )
          : L(
            '严格按需触发（打开弹窗不发外部请求）。点击「查询额度」将调用只读 CLI 采集 5 小时 / 周额度窗口与 Credits，消耗 0 模型额度。',
            'Strictly on-demand (opening this view runs zero CLI queries). Click "Query Quota" to fetch 5h/weekly windows and Credits read-only with 0 token spend.',
          )));
  } else if (rep?.status === 'not_implemented') {
    bodyEl = h('div', { class: 'quota-stub-box' },
      h('p', { class: 'quota-stub-msg' }, rep.message || L(
        '暂未配置该 Agent 账号；后端 QuotaProvider 与前端展示接口已预留，接入账号后可直接按需查询。',
        'Account not connected yet. Backend QuotaProvider and UI slots are ready for on-demand integration.',
      )),
      h('div', { class: 'quota-stub-slots muted' },
        h('span', { class: 'quota-model-chip' }, L('5h 限额窗口', '5h Window')),
        h('span', { class: 'quota-model-chip' }, L('周限额窗口', 'Weekly Window')),
        h('span', { class: 'quota-model-chip' }, L('重置倒计时', 'Reset Countdown')),
        h('span', { class: 'quota-model-chip' }, L('套餐 / Credits', 'Plan / Credits'))));
  } else {
    const toneCls = rep?.status === 'error' ? 'err' : 'warn';
    bodyEl = h('div', { class: `callout ${toneCls}` },
      h('div', null, rep?.message || L('额度查询未完成', 'Quota query did not complete')));
  }

  const showFoot = rep?.supported && (isFin(rep?.fetched_at_ms) || isFin(rep?.duration_ms));
  const footEl = showFoot
    ? h('div', { class: 'quota-card-foot muted tabular' },
      rep.fetched_at_ms ? span(null, L(`采集于 ${clock(rep.fetched_at_ms)}（${ago(rep.fetched_at_ms)}）`, `Fetched ${clock(rep.fetched_at_ms)} (${ago(rep.fetched_at_ms)})`)) : null,
      isFin(rep.duration_ms) ? span('mono', L(`耗时 ${fmtMs(rep.duration_ms)}`, `${fmtMs(rep.duration_ms)}`)) : null,
      rep.source ? span('tag soft-slate', quotaSourceLabel(rep.source)) : null,
      rep.status === 'ok'
        ? span(`tag ${rep.cached ? 'soft-amber' : 'soft-green'}`, rep.cached ? L('内存缓存', 'Cached') : L('本次实时', 'Live'))
        : null)
    : null;

  return h('section', { class: `quota-agent-card is-${rep?.status || 'idle'}`, 'data-agent': ag },
    h('div', { class: 'quota-card-head' },
      h('div', { class: 'quota-card-title' },
        agentTag(ag),
        h('strong', null, title),
        span(`quota-status-pill ${stMeta.cls}`, stMeta.label)),
      h('div', { class: 'quota-card-acts' },
        credits
          ? h('span', {
            class: 'quota-credits-pill mono tabular',
            title: credits.label || 'AI Credits',
          }, fmtQuotaCreditsPillText(credits))
          : null,
        actionEl)),
    bodyEl,
    footEl);
}

function quotaTabBody() {
  const hosts = sortedHosts();
  let hid = S.quotaHost || 'local';
  if (!hosts.some((x) => x.id === hid)) {
    hid = hosts[0]?.id || 'local';
    S.quotaHost = hid;
  }
  const snap = S.quotaByHost.get(hid) || null;
  const hostErr = S.quotaErrByHost.get(hid) || null;
  const loadingAny = isQuotaHostLoading(hid);

  const hostPills = h('div', { class: 'quota-host-pills', role: 'tablist', 'aria-label': L('选择查询主机', 'Select Host') },
    hosts.map((hostRec) => {
      const active = hostRec.id === hid;
      const dotCls = hostRec.status === 'offline' ? 'offline' : hostRec.status === 'degraded' ? 'degraded' : 'live';
      return h('button', {
        type: 'button',
        role: 'tab',
        class: `quota-host-pill${active ? ' on' : ''}`,
        'aria-selected': active ? 'true' : 'false',
        title: hostRec.id === 'local' ? hostDisplayName(hostRec.id) : `${hostDisplayName(hostRec.id)} (${hostRec.id})`,
        onclick: () => {
          S.quotaHost = hostRec.id;
          UI.quotaResetConfirm = null;
          if (!S.quotaByHost.has(hostRec.id) && !S.quotaErrByHost.has(hostRec.id)) {
            loadQuotaCache(hostRec.id);
          }
          APP.rerender();
        },
      },
      h('i', { class: `dot dot-${dotCls}`, 'aria-hidden': 'true' }),
      span(null, hostDisplayName(hostRec.id)));
    }));

  const qPinMode = UI.quotaDisplayMode || 'auto';
  const pinOpts = [
    ['auto', L('自动', 'Auto')],
    ['agy', 'AGY'],
    ['codex', 'Codex'],
    ['dsh', 'DSH'],
    ...(qPinMode === 'both' ? [['both', L('双显', 'Both')]] : []),
    ['all', L('全显', 'All')],
  ];
  const pinSeg = h('div', { class: 'quota-pin-wrap' },
    span('muted', L('顶栏胶囊：', 'Topbar:')),
    h('div', { class: 'view-seg quota-pin-seg', role: 'radiogroup', 'aria-label': L('顶栏额度显示偏好', 'Topbar quota pill mode') },
      pinOpts.map(([val, lbl]) => h('button', {
        type: 'button',
        role: 'radio',
        class: qPinMode === val ? 'on' : '',
        'aria-checked': qPinMode === val ? 'true' : 'false',
        onclick: () => setQuotaDisplayMode(val),
      }, lbl))));

  const toolbar = h('div', { class: 'quota-toolbar' },
    hostPills,
    h('div', { class: 'quota-toolbar-right' },
      pinSeg,
      span('tag soft-slate quota-policy-badge', L('按需查询 · 不后台轮询', 'On-demand · No polling'))));

  let cardsEl;
  if (!snap && !hostErr) {
    cardsEl = skeleton(5);
  } else if (snap) {
    const agents = Array.isArray(snap.agents) ? snap.agents : [];
    const liveAgents = agents.filter((a) => a?.supported);
    const stubAgents = agents.filter((a) => !a?.supported);
    cardsEl = h('div', { class: 'stack' },
      liveAgents.map((r) => renderQuotaAgentCard(r, hid)),
      stubAgents.length
        ? h('div', { class: 'quota-stub-grid' }, stubAgents.map((r) => renderQuotaAgentCard(r, hid)))
        : null);
  } else {
    cardsEl = null;
  }

  return h('div', { class: 'stack' },
    toolbar,
    hostErr
      ? errorBanner(
        L(`查询「${hostDisplayName(hid)}」额度失败：${hostErr}`, `Failed to query quota on "${hostDisplayName(hid)}": ${hostErr}`),
        L('重试全部', 'Retry All'),
        () => refreshAllQuota(hid),
      )
      : null,
    cardsEl);
}

const USAGE_AGENT_ORDER = ['claude', 'codex', 'agy', 'dsh'];

function usageModalBody() {
  const activeTab = UI.usageTab === 'quota' ? 'quota' : 'tokens';
  const modeTabs = h('div', { class: 'view-seg usage-mode-seg', role: 'tablist', 'aria-label': L('统计与额度切换', 'Usage & Quota View') },
    h('button', {
      type: 'button',
      role: 'tab',
      class: activeTab === 'tokens' ? 'on' : '',
      'aria-selected': activeTab === 'tokens' ? 'true' : 'false',
      onclick: () => {
        UI.usageTab = 'tokens';
        if (S.usageState === 'idle') loadUsage(S.usageDays);
        APP.rerender();
      },
    }, L('Token 消耗', 'Token Usage')),
    h('button', {
      type: 'button',
      role: 'tab',
      class: activeTab === 'quota' ? 'on' : '',
      'aria-selected': activeTab === 'quota' ? 'true' : 'false',
      onclick: () => {
        UI.usageTab = 'quota';
        const hid = S.quotaHost || 'local';
        if (!S.quotaByHost.has(hid) && !S.quotaErrByHost.has(hid)) loadQuotaCache(hid);
        APP.rerender();
      },
    }, L('账号额度', 'Account Quota')));

  if (activeTab === 'quota') {
    const hid = S.quotaHost || 'local';
    const snap = S.quotaByHost.get(hid);
    const agents = Array.isArray(snap?.agents) ? snap.agents : [];
    const totalCount = agents.length || USAGE_AGENT_ORDER.length;
    const busyCount = agents.length
      ? agents.filter((a) => a?.agent && isQuotaAgentLoading(hid, a.agent)).length
      : (S.quotaLoading.has(`${hid}:all`)
        ? totalCount
        : [...S.quotaLoading].filter((k) => k.startsWith(`${hid}:`)).length);
    const loadingAny = busyCount > 0 || isQuotaHostLoading(hid);
    const hasIdleSupported = !agents.length || agents.some((a) => a?.supported && a?.status === 'idle');
    const doneCount = Math.max(0, totalCount - busyCount);
    const headBtnLabel = loadingAny
      ? L(`查询中 (${doneCount}/${totalCount})…`, `Querying (${doneCount}/${totalCount})…`)
      : hasIdleSupported
        ? L(`一键查询全部 (${totalCount})`, `Query All (${totalCount})`)
        : L(`一键刷新全部 (${totalCount})`, `Refresh All (${totalCount})`);
    const headBtnCls = hasIdleSupported ? 'primary sm' : 'sm';
    const okAgents = agents.filter((a) => a?.status === 'ok');
    const anyLive = okAgents.some((a) => !a.cached);
    const allCached = okAgents.length > 0 && !anyLive;
    return h('div', { class: 'modal-shell usage-modal' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      h('div', { class: 'modal-head' },
        h('div', { class: 'stack-xs' },
          modeTabs,
          h('span', { class: 'muted', style: 'font-size:11.5px' }, L('仅在您主动点击查询或刷新时读取各主机 Agent 账户限额，绝不后台轮询。', 'Queries host CLI account limits only when you explicitly click Query or Refresh.'))),
        h('div', { class: 'usage-head-acts' },
          btn(headBtnLabel, {
            cls: headBtnCls,
            disabled: loadingAny,
            title: L(
              '并发查询当前主机全部 4 个 Agent（AGY · Codex · DSH · Claude）的账户额度',
              'Query all 4 agents (AGY, Codex, DSH, Claude) concurrently on this host',
            ),
            onclick: () => refreshAllQuota(hid),
          }),
          btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal }))),
      h('div', { class: 'modal-body stack' }, quotaTabBody()),
      h('div', { class: 'modal-foot' },
        snap?.updated_ms
          ? h('span', { class: 'muted tabular', style: 'font-size:12px;margin-right:auto' }, L(
            allCached
              ? `进程内存缓存 · 上次查询 ${clock(snap.updated_ms)}（${ago(snap.updated_ms)}）`
              : `最近实时查询 ${clock(snap.updated_ms)}（${ago(snap.updated_ms)}）`,
            allCached
              ? `In-memory cache · queried ${clock(snap.updated_ms)} (${ago(snap.updated_ms)})`
              : `Queried live ${clock(snap.updated_ms)} (${ago(snap.updated_ms)})`,
          ))
          : h('span', { class: 'muted', style: 'font-size:12px;margin-right:auto' }, L('按需实时查询 · 本次进程尚未采集该主机配额', 'On-demand · no quota fetched in this daemon run yet')),
        btn(L('关闭', 'Close'), { cls: 'primary', onclick: closeModal })));
  }

  const days = S.usageDays || 14;
  const data = S.usage;
  const loading = S.usageState === 'loading';
  const rangeBtns = h('div', { class: 'view-seg', role: 'tablist', 'aria-label': L('统计周期', 'Date range') },
    [7, 14, 30].map((d) => h('button', {
      type: 'button',
      role: 'tab',
      class: days === d ? 'on' : '',
      'aria-selected': days === d ? 'true' : 'false',
      onclick: () => loadUsage(d),
    }, L(`${d} 天`, `${d}d`))));

  let content;
  if (!data && S.usageState === 'err') {
    content = errorBanner(
      L(`加载 Token 统计失败：${S.usageErr || ''}`, `Failed to load token usage: ${S.usageErr || ''}`),
      L('重试', 'Retry'),
      () => loadUsage(days),
    );
  } else if (!data) {
    content = skeleton(6);
  } else {
    const daily = Array.isArray(data.daily) ? data.daily : [];
    const maxTot = Math.max(1, ...daily.map((b) => (isFin(b?.total_tokens) ? b.total_tokens : 0)));
    const rangeTot = Math.max(0, data.range_totals?.total_tokens || 0);
    const rangeHit = (data.range_totals?.cache_read_tokens || 0) > 0
      ? cacheHitRate(data.range_totals?.input_tokens, data.range_totals?.cache_read_tokens)
      : null;
    const agentEntries = Object.entries(data.by_agent_range || {})
      .filter(([, tot]) => (tot?.total_tokens || 0) > 0)
      .sort((a, b) => (b[1]?.total_tokens || 0) - (a[1]?.total_tokens || 0));

    const selDay = daily.find((b) => b.date === S.usageSelDate) || daily[daily.length - 1] || null;
    const tickStep = days <= 10 ? 1 : days <= 16 ? 2 : 5;

    const chartBars = daily.map((b, idx) => {
      const tot = isFin(b?.total_tokens) ? b.total_tokens : 0;
      const fillPct = tot > 0 ? Math.max(4, Math.round((tot / maxTot) * 100)) : 0;
      const byAg = b?.by_agent || {};
      const segKeys = [
        ...USAGE_AGENT_ORDER.filter((ag) => (byAg[ag]?.total_tokens || 0) > 0),
        ...Object.keys(byAg).filter((ag) => !USAGE_AGENT_ORDER.includes(ag) && (byAg[ag]?.total_tokens || 0) > 0),
      ];
      const segs = segKeys.map((ag) => {
        const v = byAg[ag]?.total_tokens || 0;
        const cls = USAGE_AGENT_ORDER.includes(ag) ? `a-${ag}` : 'a-other';
        return h('span', { class: `usage-bar-seg ${cls}`, style: `flex-grow:${Math.max(1, v)}` });
      });
      const isLast = idx === daily.length - 1;
      const showTick = idx === 0 || isLast || (idx % tickStep === 0 && (daily.length - 1 - idx) >= Math.ceil(tickStep / 2));
      const agTip = segKeys.map((ag) => `${ag} ${fmtTokens(byAg[ag]?.total_tokens || 0)}`).join(' · ');
      const barHit = (b?.cache_read_tokens || 0) > 0 ? cacheHitRate(b?.input_tokens, b?.cache_read_tokens) : null;
      const hitTip = barHit != null ? L(` · 命中率 ${fmtHitRate(barHit)}`, ` · ${fmtHitRate(barHit)} hit`) : '';
      const tip = `${b.date}: ${fmtTokens(tot)} tokens${hitTip}${agTip ? ` (${agTip})` : ''}`;
      return h('button', {
        type: 'button',
        class: `usage-bar-col${selDay && selDay.date === b.date ? ' is-sel' : ''}`,
        title: tip,
        'aria-label': tip,
        onclick: () => { S.usageSelDate = b.date; APP.rerender(); },
      },
      h('span', { class: 'usage-bar-track' },
        tot > 0 ? h('span', { class: 'usage-bar-fill', style: `height:${fillPct}%` }, segs) : null),
      h('span', { class: 'usage-bar-tick' }, showTick ? b.date.slice(5) : ''));
    });

    const selHit = selDay && (selDay.cache_read_tokens || 0) > 0
      ? cacheHitRate(selDay.input_tokens, selDay.cache_read_tokens)
      : null;
    const selAgText = selDay
      ? Object.entries(selDay.by_agent || {})
        .filter(([, v]) => (v?.total_tokens || 0) > 0)
        .sort((a, b) => (b[1]?.total_tokens || 0) - (a[1]?.total_tokens || 0))
        .map(([ag, v]) => `${ag} ${fmtTokens(v.total_tokens)}`)
        .join(' · ')
      : '';

    const topSessions = Array.isArray(data.top_sessions) ? data.top_sessions : [];

    content = h('div', { class: 'stack' },
      S.usageState === 'err' && S.usageErr
        ? errorBanner(L(`刷新失败：${S.usageErr}`, `Refresh failed: ${S.usageErr}`), L('重试', 'Retry'), () => loadUsage(days))
        : null,
      h('div', { class: 'usage-kpi-grid' },
        usageKpiCard(L('今日消耗', 'Today'), data.today),
        usageKpiCard(L('近 7 日消耗', 'Last 7 days'), data.last_7_days),
        usageKpiCard(L('近 30 日消耗', 'Last 30 days'), data.last_30_days)),
      agentEntries.length
        ? h('div', { class: 'usage-agent-bar' },
          h('span', { class: 'sec-h', style: 'margin:0' }, L(
            `近 ${data.days} 日总计 · ${fmtTokens(rangeTot)}${rangeHit != null ? ` · 缓存命中率 ${fmtHitRate(rangeHit)}` : ''}`,
            `${data.days}d total · ${fmtTokens(rangeTot)}${rangeHit != null ? ` · ${fmtHitRate(rangeHit)} cache hit` : ''}`,
          )),
          h('div', { class: 'usage-agent-pills' },
            agentEntries.map(([ag, tot]) => {
              const v = tot?.total_tokens || 0;
              const share = rangeTot > 0 ? Math.round((v / rangeTot) * 100) : 0;
              const agHit = (tot?.cache_read_tokens || 0) > 0 ? cacheHitRate(tot?.input_tokens, tot?.cache_read_tokens) : null;
              return h('span', {
                class: 'usage-agent-pill',
                title: L(
                  `输入 ${fmtTokens(tot.input_tokens)} · 输出 ${fmtTokens(tot.output_tokens)} · 缓存 ${fmtTokens(tot.cache_read_tokens)}${agHit != null ? ` · 命中率 ${fmtHitRate(agHit)}` : ''}`,
                  `In ${fmtTokens(tot.input_tokens)} · Out ${fmtTokens(tot.output_tokens)} · Cache ${fmtTokens(tot.cache_read_tokens)}${agHit != null ? ` · ${fmtHitRate(agHit)} hit` : ''}`,
                ),
              }, agentTag(ag), h('span', null, `${fmtTokens(v)} (${share}%)`));
            })))
        : null,
      h('div', { class: 'usage-chart-card' },
        h('div', { class: 'row', style: 'justify-content:space-between' },
          h('span', { class: 'sec-h', style: 'margin:0' }, L(`每日消耗趋势（近 ${data.days} 天）`, `Daily usage (last ${data.days} days)`)),
          h('div', { class: 'usage-legend' },
            USAGE_AGENT_ORDER.map((ag) => h('span', { class: 'usage-legend-item' }, h('i', { class: `usage-legend-dot a-${ag}` }), ag)))),
        daily.length ? h('div', { class: 'usage-chart-cols' }, chartBars)
          : h('div', { class: 'muted', style: 'font-size:13px;padding:12px 0' }, L('暂无每日数据', 'No daily data yet')),
        selDay ? h('div', { class: 'usage-day-detail' },
          h('span', { class: 'row', style: 'gap:8px' },
            h('strong', null, selDay.date),
            span('tag', L(`${selDay.session_count || 0} 个会话`, `${selDay.session_count || 0} sessions`))),
          h('span', null,
            L(
              `总计 ${fmtTokens(selDay.total_tokens || 0)}（输入 ${fmtTokens(selDay.input_tokens || 0)} · 输出 ${fmtTokens(selDay.output_tokens || 0)}${(selDay.cache_read_tokens || 0) > 0 ? ` · 缓存 ${fmtTokens(selDay.cache_read_tokens)}${selHit != null ? ` (${fmtHitRate(selHit)})` : ''}` : ''}）${selAgText ? ` · ${selAgText}` : ''}`,
              `Total ${fmtTokens(selDay.total_tokens || 0)} (in ${fmtTokens(selDay.input_tokens || 0)} · out ${fmtTokens(selDay.output_tokens || 0)}${(selDay.cache_read_tokens || 0) > 0 ? ` · cache ${fmtTokens(selDay.cache_read_tokens)}${selHit != null ? ` (${fmtHitRate(selHit)})` : ''}` : ''})${selAgText ? ` · ${selAgText}` : ''}`,
            ))) : null),
      h('div', { class: 'stack-xs' },
        h('div', { class: 'row', style: 'justify-content:space-between' },
          h('span', { class: 'sec-h', style: 'margin:0' }, L(`会话消耗排行（近 ${data.days} 天 Top ${topSessions.length}）`, `Top Sessions (last ${data.days}d)`)),
          h('span', { class: 'muted', style: 'font-size:12px' }, L('点击在线会话可直接跳转', 'Click active sessions to jump'))),
        topSessions.length
          ? h('div', { class: 'usage-sessions-scroll' },
            h('table', { class: 'tbl usage-tbl' },
              h('thead', null,
                h('tr', null,
                  h('th', null, L('会话', 'Session')),
                  h('th', null, L('模型', 'Model')),
                  h('th', { class: 'num' }, L('输入 / 输出', 'In / Out')),
                  h('th', { class: 'num' }, L('缓存命中率', 'Cache Hit')),
                  h('th', { class: 'num' }, L('总消耗', 'Total')),
                  h('th', { class: 'num' }, L('最近活跃', 'Last active')))),
              h('tbody', null,
                topSessions.map((item) => {
                  const live = S.sessions.get(item.session_id);
                  const clickable = Boolean(live);
                  const lbl = live ? sessionLabel(live) : (item.label || short(item.session_id, 14));
                  const isLive = Boolean(item.active || (live && live.state !== 'ended'));
                  const itemHit = cacheHitRate(item.input_tokens, item.cache_read_tokens);
                  const itemHitTone = itemHit != null ? cacheHitTone(itemHit) : 'muted';
                  const openRow = () => {
                    if (!clickable) return;
                    closeModal();
                    APP.openSession(item.session_id);
                  };
                  return h('tr', {
                    class: `usage-sess-row${clickable ? ' is-clickable' : ''}`,
                    tabindex: clickable ? '0' : undefined,
                    role: clickable ? 'button' : undefined,
                    title: clickable ? L(`跳转到会话 ${lbl}`, `Open session ${lbl}`) : item.session_id,
                    onclick: clickable ? openRow : undefined,
                    onkeydown: clickable ? (e) => {
                      if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openRow(); }
                    } : undefined,
                  },
                  h('td', null,
                    h('div', { class: 'row', style: 'gap:6px;flex-wrap:nowrap;min-width:0' },
                      agentTag(item.agent),
                      h('span', { class: 'trunc', style: 'max-width:150px;font-weight:500', title: item.session_id }, lbl),
                      isLive ? span('tag soft-green', L('在线', 'Live')) : null)),
                  h('td', null, item.model ? modelTag(item.model) : span('muted', '—')),
                  h('td', {
                    class: 'num mono',
                    title: item.cache_read_tokens > 0
                      ? L(`缓存命中 ${fmtTokens(item.cache_read_tokens)}`, `Cache read ${fmtTokens(item.cache_read_tokens)}`)
                      : undefined,
                  }, `${fmtTokens(item.input_tokens)} / ${fmtTokens(item.output_tokens)}`),
                  h('td', {
                    class: `num mono usage-hit-cell is-${itemHitTone}`,
                    title: itemHit != null
                      ? L(`缓存命中 ${fmtTokens(item.cache_read_tokens || 0)} / 输入 ${fmtTokens(item.input_tokens || 0)}`, `Cache read ${fmtTokens(item.cache_read_tokens || 0)} / In ${fmtTokens(item.input_tokens || 0)}`)
                      : undefined,
                  }, itemHit != null ? fmtHitRate(itemHit) : '—'),
                  h('td', { class: 'num mono' }, h('strong', null, fmtTokens(item.total_tokens))),
                  h('td', { class: 'num muted' }, item.last_active_ms ? ago(item.last_active_ms) : '—'));
                }))))
          : emptyState(L('暂无会话用量记录', 'No session token usage recorded yet'), L('随后台扫描及对话产生的新回合会自动累计到此处。', 'Historical transcripts and live turns will appear here automatically.'))));
  }

  return h('div', { class: 'modal-shell usage-modal' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('div', { class: 'stack-xs' },
        modeTabs,
        data?.tz_offset ? h('span', { class: 'muted mono', style: 'font-size:11.5px' }, L(`统计时区 UTC${data.tz_offset} · 按本地日历切分`, `Timezone UTC${data.tz_offset} · local calendar day`)) : null),
      h('div', { class: 'usage-head-acts' },
        rangeBtns,
        btn(loading ? L('刷新中…', 'Refreshing…') : L('刷新', 'Refresh'), {
          cls: 'sm',
          disabled: loading,
          onclick: () => loadUsage(days),
        }),
        btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal }))),
    h('div', { class: 'modal-body stack' }, content),
    h('div', { class: 'modal-foot' },
      data?.updated_ms ? h('span', { class: 'muted tabular', style: 'font-size:12px;margin-right:auto' }, L(`更新于 ${clock(data.updated_ms)}`, `Updated ${clock(data.updated_ms)}`)) : null,
      btn(L('关闭', 'Close'), { cls: 'primary', onclick: closeModal })));
}

function suspendFreshModalBody() {
  const sid = UI.suspendFreshSessionId;
  const s = sid ? S.sessions.get(sid) : null;
  if (!s || !canSuspendSession(s)) {
    return h('div', { class: 'modal-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      h('div', { class: 'modal-head' },
        h('h3', null, L('休眠确认', 'Confirm Suspend')),
        btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
      h('div', { class: 'modal-body stack' },
        h('p', { class: 'muted' }, L('该会话当前状态已变更，无法执行休眠。', 'This session can no longer be suspended.'))),
      h('div', { class: 'modal-foot' },
        btn(L('知道了', 'Close'), { cls: 'primary', onclick: closeModal })));
  }
  const label = sessionLabel(s);
  const paneBadge = paneDisplayId(s);
  const hid = hostOf(s);
  return h('div', { class: 'modal-shell' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('以新会话模式休眠？', 'Suspend Without Resume ID?')),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      h('div', { class: 'close-target-card' },
        h('div', { class: 'close-target-head' },
          h('div', { class: 'row', style: 'gap:7px' },
            h('i', { class: `dot dot-${s.state}`, title: stateText(s.state) }),
            agentTag(s.agent),
            h('span', { class: 'close-target-name' }, label)),
          statusInd(s.state, stateText(s.state))),
        h('div', { class: 'close-target-meta' },
          span('muted', `${L('主机', 'Host')}: ${hostDisplayName(hid, s)}`),
          s.tmux_target ? [span('dim', '·'), h('code', null, s.tmux_target)] : null,
          paneBadge ? [span('dim', '·'), h('code', null, paneBadge)] : null)),
      h('div', { class: 'callout warn' },
        L(
          '当前未识别到该窗口的可恢复对话 ID（常见于尚未发出任何消息的空白启动窗口，或暂未产生对话日志的远端终端）。',
          'No resumable conversation ID is currently associated with this pane (typically a fresh blank prompt with no user turns yet, or an unindexed remote session).',
        )),
      h('p', { class: 'muted', style: 'font-size:13.5px;line-height:1.6' },
        L(
          '如果现在休眠：后台仍会结束当前 Agent 进程以释放 CPU/内存并保留终端窗格；但下次点击「唤醒」或在终端按 Enter 时，将在同一目录重开一个全新的空白会话（不会带回之前仅留在屏幕上的输出）。',
          'If you continue: the agent process will exit to reclaim CPU/RAM and keep this pane open, and waking it later will launch a fresh interactive session in the same directory.',
        ))),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeModal }),
      btn(L('仍要休眠（释放进程）', 'Suspend Anyway'), {
        cls: 'primary',
        busyKey: `suspend:${s.session_id}`,
        onclick: () => suspendSessionApi(s.session_id, { allowFresh: true }),
      })));
}

function closeSessionModalBody() {
  const sid = UI.closeSessionId;
  const s = sid ? S.sessions.get(sid) : null;
  if (!s || !canCloseSessionWindow(s)) {
    return h('div', { class: 'modal-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      h('div', { class: 'modal-head' },
        h('h3', null, L('关闭窗口', 'Close Window')),
        btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
      h('div', { class: 'modal-body stack' },
        h('p', { class: 'muted' }, L('该会话已结束或当前无法关闭。', 'This session has already ended or can no longer be closed.'))),
      h('div', { class: 'modal-foot' },
        btn(L('知道了', 'Close'), { cls: 'primary', onclick: closeModal })));
  }
  const siblings = siblingSplitPanesOf(s);
  const isSplit = siblings.length > 0;
  const isDetachedArchive = !String(s.pane || '').trim() && s.state === 'suspended';
  const label = sessionLabel(s);
  const paneBadge = paneDisplayId(s);
  const mux = muxKindOf(s);
  const hid = hostOf(s);
  const busyKey = `close-session:${s.session_id}`;
  const title = isDetachedArchive
    ? L('归档已休眠会话', 'Archive Suspended Session')
    : (isSplit ? L('关闭窗格', 'Close Pane') : L('关闭窗口', 'Close Window'));
  const confirmLabel = isDetachedArchive
    ? L('确认归档', 'Archive')
    : (isSplit ? L('确认关闭窗格', 'Close Pane') : L('确认关闭', 'Close Window'));
  const siblingPreview = siblings
    .slice(0, 3)
    .map((x) => (x.tmux_target ? `${sessionLabel(x)} (${x.tmux_target})` : sessionLabel(x)))
    .join(', ')
    + (siblings.length > 3 ? ` +${siblings.length - 3}` : '');

  return h('div', { class: 'modal-shell' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, title),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      h('div', { class: 'close-target-card' },
        h('div', { class: 'close-target-head' },
          h('div', { class: 'row', style: 'gap:7px' },
            h('i', { class: `dot dot-${s.state}`, title: stateText(s.state) }),
            agentTag(s.agent),
            h('span', { class: 'close-target-name' }, label)),
          statusInd(s.state, stateText(s.state))),
        h('div', { class: 'close-target-meta' },
          span('muted', `${L('主机', 'Host')}: ${hostDisplayName(hid, s)}`),
          s.tmux_target ? [span('dim', '·'), h('code', null, s.tmux_target)] : null,
          paneBadge ? [span('dim', '·'), h('code', null, paneBadge)] : null)),
      isDetachedArchive
        ? h('p', { class: 'muted', style: 'font-size:13.5px;line-height:1.6' },
          L(
            '该休眠会话当前未绑定活动终端窗格（常见于接力新开后保留的历史记录）。确认后将归档为「已结束」状态，不会关闭任何正在运行的窗口，历史对话仍可在侧栏「含已结束」中查阅。',
            'This suspended session has no live terminal pane (typically history preserved after a rollover). Archiving marks it as Ended without closing any live window; its transcript remains accessible under "Include Ended".',
          ))
        : isSplit
          ? h('div', { class: 'close-split-note' },
            h('span', null, L(
              `此操作将终止并仅关闭当前窗格；同一 tmux 窗口内的其余 ${siblings.length} 个分屏窗格将保持运行、不受影响。`,
              `This will terminate and close only this pane. The other ${siblings.length} sibling split ${siblings.length === 1 ? 'pane' : 'panes'} in the same tmux window will remain untouched.`,
            )),
            siblingPreview ? h('span', { class: 'close-split-list' }, `${siblings.length === 1 ? L('保留的分屏：', 'Untouched split pane: ') : L('保留的分屏：', 'Untouched split panes: ')}${siblingPreview}`) : null)
          : h('p', { class: 'muted', style: 'font-size:13.5px;line-height:1.6' },
            mux === 'zellij'
              ? L(
                '此操作将终止该会话中的进程并关闭对应的 Zellij 窗格，其他标签页与窗口不受影响。',
                'This will terminate the running process and close the Zellij pane. Other tabs and windows remain untouched.',
              )
              : L(
                '此操作将终止该会话中的进程并关闭对应的 tmux 窗口，所属 tmux 会话中的其他窗口不受影响。',
                'This will terminate the running process and close the tmux window. Other windows in the tmux session remain untouched.',
              )),
      s.state === 'working'
        ? h('div', { class: 'callout warn' }, L(
          '该会话当前正在运行中，关闭会中断正在执行的任务。',
          'This session is currently working; closing it will interrupt the active run.',
        ))
        : null),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeModal }),
      btn(confirmLabel, {
        cls: 'danger-primary',
        busyKey,
        onclick: () => closeSessionApi(s.session_id, { isSplitPane: isSplit }),
      })));
}

function renameHostModalBody() {
  const hostId = UI.renameHostId || 'local';
  const curName = hostDisplayName(hostId);
  const submit = () => {
    const next = draft('host:rename', curName).trim();
    if (!next) { toast(L('主机名称不能为空', 'Host name cannot be empty'), 'warn'); return; }
    renameHostApi(hostId, next);
  };
  const inp = field('host:rename', {
    class: 'inp',
    placeholder: L('输入主机显示名称（如 腾讯云 GPU / 办公 Mac）…', 'Enter host display name (e.g. Cloud GPU / Office Mac)…'),
    autocomplete: 'off',
  }, curName);
  inp.addEventListener('keydown', (e) => { if (e.key === 'Enter' && !e.isComposing) { e.preventDefault(); submit(); } });
  return h('div', { class: 'modal-shell' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' }, h('h3', null, L('重命名主机', 'Rename Host')), btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      hostId === 'local'
        ? h('p', { class: 'muted' },
          L(
            '修改此电脑在控制台与通知中的显示名称（如 wujie-mac / 办公 Mac），不影响现有会话连接。',
            'Change how this computer is labeled across the console and notifications (e.g. wujie-mac / Office Mac); active sessions stay connected.',
          ))
        : h('p', { class: 'muted' },
          L('仅修改显示名称，不可变主机 ID ', 'Only the display name changes; immutable host ID '),
          h('code', null, hostId),
          L(' 与面板前缀 ', ' and pane prefix '),
          h('code', null, `${hostId}:%...`),
          L(' 保持稳定。', ' stay unchanged.')),
      h('div', null, h('label', { class: 'lbl' }, L('主机显示名称', 'Host display name')), inp)),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeModal }),
      btn(L('保存名称', 'Save Name'), { cls: 'primary', busyKey: `rename-host:${hostId}`, onclick: submit })));
}

function computeBackupModalSig(hid) {
  const hostOrderSig = sortedHosts()
    .filter((x) => (x.kind || (x.id === 'local' ? 'local' : 'peer')) !== 'peer')
    .map((x) => `${x.id}:${x.status}:${x.display_name || ''}`)
    .join(',');
  const snapsSig = (Array.isArray(UI.backupSnapshots) ? UI.backupSnapshots : [])
    .map((s) => `${s.file_name}:${s.created_ms}:${s.session_count}:${s.pane_count}:${s.resumable_agent_count}`)
    .join(',');
  const repSig = UI.backupLastReport ? JSON.stringify(UI.backupLastReport) : '';
  const busySig = [`backup:${hid}`, 'backup:all', `restore-dry:${hid}`, `restore:${hid}`, `backups-list:${hid}`, `probe-host:${hid}`]
    .filter((k) => UI.busy.has(k))
    .join(',');
  return [
    'backup',
    getLang(),
    hid,
    UI.backupMode || 'preserve',
    UI.backupFile || '',
    hostOrderSig,
    hostBackupsDiffSig(S.hostBackups),
    snapsSig,
    repSig,
    busySig,
  ].join('|');
}

function backupModeDescription(mode) {
  switch (mode) {
    case 'suspended':
      return L(
        '所有可续聊 Agent 以轻量化休眠占位符重建（不立即启动 CLI，最省内存；点击唤醒后再原地续聊）。',
        'Recreate all resumable agents as lightweight suspended placeholders (minimal RAM; click Wake to resume in-place).',
      );
    case 'active':
      return L(
        '所有可续聊 Agent 立即拉起 CLI（多会话时自动错峰启动，并保留原模型与思考强度）。',
        'Launch all resumable agent CLIs immediately (staggered launch, preserving model & effort).',
      );
    default:
      return L(
        '保持关机/重启前各会话的休眠或活跃状态：休眠过的继续占位省内存，原本活跃的直接拉活。',
        'Preserve each session’s pre-reboot state: suspended stays placeholder, active launches immediately.',
      );
  }
}

function backupModalBody() {
  const hid = UI.backupHostId || 'local';
  const backupHosts = sortedHosts().filter((hr) => (hr.kind || (hr.id === 'local' ? 'local' : 'peer')) !== 'peer');
  const hRec = hostRecord(hid);
  const bk = S.hostBackups.get(hid) || null;
  const hName = bk?.display_name || hostDisplayName(hid);
  const hKind = bk?.kind || hRec?.kind || (hid === 'local' ? 'local' : 'ssh');
  const online = bk ? Boolean(bk.online) : (hid === 'local' || hRec?.status !== 'offline');
  const hStatus = hRec?.status || (online ? 'online' : 'offline');
  const remoteOffline = hid !== 'local' && !online;

  const hostPills = backupHosts.length > 1
    ? h('div', { class: 'backup-modal-hosts', role: 'tablist', 'aria-label': L('选择主机', 'Select Host') },
      backupHosts.map((hr) => {
        const active = hr.id === hid;
        const hBk = S.hostBackups.get(hr.id);
        const dotCls = hr.status === 'offline' ? 'offline' : hr.status === 'degraded' ? 'degraded' : 'live';
        return h('button', {
          type: 'button',
          role: 'tab',
          class: `quota-host-pill${active ? ' on' : ''}`,
          'aria-selected': active ? 'true' : 'false',
          onclick: () => {
            if (hr.id === hid) return;
            UI.backupHostId = hr.id;
            UI.backupFile = '';
            UI.backupSnapshots = [];
            UI.backupLastReport = null;
            APP.schedule();
            loadHostBackupsStatus({ silent: true });
            listHostBackupsApi(hr.id, { silent: true });
          },
        },
        h('i', { class: `dot dot-${dotCls}`, 'aria-hidden': 'true' }),
        span(null, hostDisplayName(hr.id)),
        hBk?.reboot_restore_recommended
          ? span('tag soft-amber', L('待恢复', 'Restore'))
          : null);
      }))
    : null;

  const liveSessions = bk?.live_session_count ?? [...S.sessions.values()].filter((s) => !s.is_subagent && s.state !== 'ended' && hostOf(s) === hid).length;
  const workingCount = bk?.working_count ?? 0;
  const hasSnapshot = Boolean(bk?.has_snapshot);
  const snapSess = bk?.session_count ?? 0;
  const snapWin = bk?.window_count ?? 0;
  const snapPane = bk?.pane_count ?? 0;
  const snapZj = bk?.zellij_session_count ?? 0;
  const resumable = bk?.resumable_agent_count ?? 0;
  const suspCnt = bk?.suspended_agent_count ?? 0;
  const actCnt = bk?.active_agent_count ?? 0;
  const nonResumable = bk?.non_resumable_agent_count ?? 0;
  const workingSessions = Array.isArray(bk?.working_sessions) ? bk.working_sessions : [];
  const nonResumableSessions = Array.isArray(bk?.non_resumable_sessions) ? bk.non_resumable_sessions : [];

  const hostCard = h('div', { class: 'backup-modal-host' },
    h('div', { class: 'backup-modal-host-top' },
      h('div', { class: 'row', style: 'gap:7px;min-width:0;flex-wrap:wrap' },
        h('i', { class: `dot dot-${hStatus}` }),
        h('strong', { style: 'font-size:14px' }, hName),
        h('code', null, hid),
        span('tag', hKind === 'ssh' ? 'SSH' : L('本机', 'Local')),
        span(`tag ${online ? 'soft-green' : 'soft-red'}`, hostStatusLabel(hStatus))),
      h('div', { class: 'row', style: 'gap:6px;flex-wrap:wrap' },
        span('tag tabular', L(`当前活跃 ${liveSessions}`, `Live ${liveSessions}`)),
        bk?.auto_restore_on_reboot
          ? span('tag soft-blue', L('已开启开机自动恢复', 'Auto-restore enabled'))
          : span('tag', L('手动按需恢复', 'Manual restore')))),
    hasSnapshot && bk?.latest_created_ms
      ? h('div', { class: 'backup-modal-snap-meta muted tabular' },
        span(null, L(`最近快照：${clock(bk.latest_created_ms)}（${ago(bk.latest_created_ms)}）`, `Latest snapshot: ${clock(bk.latest_created_ms)} (${ago(bk.latest_created_ms)})`)),
        bk.latest_path ? h('code', { class: 'backup-modal-path' }, bk.latest_path) : null)
      : h('div', { class: 'backup-modal-snap-meta muted' },
        bk
          ? L('该主机尚无已保存快照。', 'No saved snapshot on this host yet.')
          : L('正在加载主机快照状态…', 'Loading host backup status…')));

  const offlineWarn = remoteOffline
    ? h('div', { class: 'callout err' },
      h('span', null, L(
        `远程主机「${hName}」当前离线，无法实时拍照或远程恢复。可先重连后再操作。`,
        `Remote host "${hName}" is currently offline — reconnect before backing up or restoring.`,
      )),
      btn(L('重连', 'Retry'), {
        cls: 'xs',
        busyKey: `probe-host:${hid}`,
        onclick: async () => {
          const r = await probeHostApi(hid);
          if (r && r.status !== 'offline') {
            await loadHostBackupsStatus({ silent: true });
            await listHostBackupsApi(hid, { silent: true });
          }
        },
      }))
    : null;

  const metricsGrid = h('div', { class: 'backup-modal-metrics' },
    h('div', { class: 'backup-metric-card' },
      span('backup-metric-lbl', L('会话 / 窗格', 'Sessions / Panes')),
      h('div', { class: 'backup-metric-val tabular' }, hasSnapshot ? `${snapSess} / ${snapPane}` : '—'),
      span('backup-metric-sub tabular', hasSnapshot
        ? L(`${snapWin} 窗口${snapZj > 0 ? ` · ${snapZj} Zellij` : ''}`, `${snapWin} win${snapZj > 0 ? ` · ${snapZj} Zellij` : ''}`)
        : L('暂无快照', 'No snapshot'))),
    h('div', { class: 'backup-metric-card' },
      span('backup-metric-lbl', L('可自动续聊', 'Resumable Agents')),
      h('div', { class: 'backup-metric-val tabular' }, hasSnapshot ? String(resumable) : '—'),
      span('backup-metric-sub tabular', hasSnapshot
        ? L(`休眠 ${suspCnt} / 活跃 ${actCnt}`, `${suspCnt} suspended / ${actCnt} active`)
        : L('Claude / Codex / AGY', 'Claude / Codex / AGY'))),
    h('div', { class: 'backup-metric-card' },
      span('backup-metric-lbl', L('运行中任务', 'Active Working')),
      h('div', { class: `backup-metric-val tabular${workingCount > 0 ? ' is-warn' : ''}` }, String(workingCount)),
      span('backup-metric-sub', workingCount > 0 ? L('建议等待完成或休眠', 'Wait or suspend first') : L('当前无执行中回合', 'No working turns'))),
    h('div', { class: 'backup-metric-card' },
      span('backup-metric-lbl', L('不可续聊会话', 'Non-Resumable')),
      h('div', { class: `backup-metric-val tabular${nonResumable > 0 ? ' is-warn' : ''}` }, hasSnapshot ? String(nonResumable) : '—'),
      span('backup-metric-sub', nonResumable > 0 ? L('缺少 resume_id', 'Missing resume_id') : L('全部支持原位续聊', 'All agents resumable'))));

  const readinessWarnItems = [];
  if (workingCount > 0) {
    readinessWarnItems.push(h('div', { class: 'backup-warn-item' },
      h('strong', null, L(
        `⚠ 当前有 ${workingCount} 个会话正在执行中：`,
        `⚠ ${workingCount} session(s) currently working:`,
      )),
      workingSessions.length
        ? h('div', { class: 'backup-warn-list mono' }, workingSessions.join(' · '))
        : null,
      h('div', { class: 'muted', style: 'font-size:12px' }, L(
        '建议等待当前回合完成或先点击「休眠」后再重启电脑，避免中断正在进行的修改。',
        'Wait for active turns to settle or suspend them before rebooting to avoid interrupting edits.',
      ))));
  }
  if (nonResumable > 0) {
    readinessWarnItems.push(h('div', { class: 'backup-warn-item' },
      h('strong', null, L(
        `⚠ 有 ${nonResumable} 个 Agent 会话缺少 resume_id：`,
        `⚠ ${nonResumable} agent session(s) lack a persistent resume_id:`,
      )),
      nonResumableSessions.length
        ? h('div', { class: 'backup-warn-list mono' }, nonResumableSessions.join(' · '))
        : null,
      h('div', { class: 'muted', style: 'font-size:12px' }, L(
        '重启恢复时将保留其终端窗口与工作目录，但无法自动续聊原对话（可先发送一条短消息或等待首次事件落盘）。',
        'Windows & directories will still be restored, without automatic conversation resume.',
      ))));
  }

  let readinessBox;
  if (readinessWarnItems.length > 0) {
    readinessBox = h('div', { class: 'callout warn stack-xs backup-modal-readiness' }, ...readinessWarnItems);
  } else if (hasSnapshot && (snapSess > 0 || snapZj > 0)) {
    readinessBox = h('div', { class: 'callout ok backup-modal-readiness' },
      L(
        `✅ 重启前检查就绪：可恢复 ${resumable}（休眠 ${suspCnt} / 活跃 ${actCnt}），无运行中任务与不可续聊阻塞。`,
        `✅ Ready for reboot: ${resumable} resumable (${suspCnt} suspended / ${actCnt} active), 0 working/non-resumable blockers.`,
      ));
  } else {
    readinessBox = h('div', { class: 'callout backup-modal-readiness' },
      L(
        '尚未保存有效快照。关机或重启前，点击下方「立即拍重启前快照」即可留存当前全部布局与续聊状态。',
        'No snapshot saved yet. Click "Take Pre-Reboot Snapshot Now" before rebooting to preserve layouts and resume IDs.',
      ));
  }

  const quickActions = h('div', { class: 'backup-modal-actions' },
    btn(L('立即拍重启前快照', 'Take Pre-Reboot Snapshot Now'), {
      cls: 'sm',
      busyKey: `backup:${hid}`,
      disabled: remoteOffline,
      title: L(`强制为 ${hName} 立即生成最新快照`, `Capture a fresh snapshot for ${hName} now`),
      onclick: () => backupHostTmuxApi({ force: true, hostId: hid }),
    }),
    btn(L('同时备份全部在线主机', 'Backup All Online Hosts'), {
      cls: 'sm',
      busyKey: 'backup:all',
      title: L('为本机及所有在线 SSH 主机同时拍下最新快照', 'Capture snapshots across local and all online SSH hosts'),
      onclick: () => backupHostTmuxApi({ force: true, allHosts: true }),
    }));

  const modeOptions = [
    ['preserve', L('按关机前状态（默认）', 'Preserve pre-reboot state (Default)')],
    ['suspended', L('全部休眠占位（省内存）', 'All suspended placeholders (Save RAM)')],
    ['active', L('全部直接拉活', 'All active immediately')],
  ];
  const curMode = modeOptions.some(([v]) => v === UI.backupMode) ? UI.backupMode : 'preserve';
  const modeSelect = h('select', {
    class: 'inp backup-modal-select',
    'aria-label': L('恢复启动模式', 'Restore mode'),
    onchange: (e) => {
      UI.backupMode = e.target.value || 'preserve';
      APP.schedule();
    },
  }, modeOptions.map(([val, lbl]) => h('option', { value: val, selected: val === curMode }, lbl)));
  modeSelect.value = curMode;

  const snaps = Array.isArray(UI.backupSnapshots) ? UI.backupSnapshots : [];
  const snapOptions = [
    h('option', { value: '', selected: !UI.backupFile }, L('最新快照 (latest.json)', 'Latest snapshot (latest.json)')),
    ...snaps.map((sn) => {
      const lbl = `${sn.file_name} (${sn.session_count}S/${sn.pane_count}P · ${L('可恢复', 'Resumable')} ${sn.resumable_agent_count} · ${clock(sn.created_ms)})`;
      return h('option', { value: sn.file_name, selected: UI.backupFile === sn.file_name }, lbl);
    }),
  ];
  const snapSelect = h('select', {
    class: 'inp mono backup-modal-select',
    'aria-label': L('选择快照版本', 'Snapshot file'),
    onchange: (e) => {
      UI.backupFile = e.target.value || '';
      APP.schedule();
    },
  }, snapOptions);
  snapSelect.value = UI.backupFile || '';

  const hasRestoreSource = hasSnapshot || snaps.length > 0 || Boolean(UI.backupFile);
  const restoreControls = h('div', { class: 'backup-modal-controls stack-sm' },
    h('div', { class: 'opt-grid backup-modal-select-grid' },
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('恢复启动策略', 'Restore Launch Mode')),
        modeSelect),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('快照版本', 'Snapshot Version')),
        snapSelect)),
    h('div', { class: 'muted', style: 'font-size:12px;line-height:1.45' }, backupModeDescription(curMode)),
    h('div', { class: 'backup-modal-restore-btns' },
      btn(L('恢复预览 (Dry Run)', 'Dry Run Preview'), {
        cls: 'sm',
        busyKey: `restore-dry:${hid}`,
        disabled: !hasRestoreSource || remoteOffline,
        onclick: () => restoreHostTmuxApi({
          hostId: hid,
          file: UI.backupFile || null,
          restoreAgents: true,
          restoreMode: curMode,
          dryRun: true,
        }),
      }),
      btn(L('立即恢复', 'Restore Now'), {
        cls: 'sm primary',
        busyKey: `restore:${hid}`,
        disabled: !hasRestoreSource || remoteOffline,
        onclick: () => restoreHostTmuxApi({
          hostId: hid,
          file: UI.backupFile || null,
          restoreAgents: true,
          restoreMode: curMode,
          dryRun: false,
        }),
      })));

  const rawLastRep = UI.backupLastReport;
  const rep = rawLastRep && Object.prototype.hasOwnProperty.call(rawLastRep, 'report')
    ? (rawLastRep.hostId === hid ? rawLastRep.report : null)
    : rawLastRep;

  let reportSection = null;
  if (rep) {
    const restoredSess = Array.isArray(rep.restored_sessions) ? rep.restored_sessions : [];
    const skippedSess = Array.isArray(rep.skipped_sessions) ? rep.skipped_sessions : [];
    const restoredZj = Array.isArray(rep.restored_zellij_sessions) ? rep.restored_zellij_sessions : [];
    const skippedZj = Array.isArray(rep.skipped_zellij_sessions) ? rep.skipped_zellij_sessions : [];
    const resumedAgents = Array.isArray(rep.resumed_agents) ? rep.resumed_agents : [];
    const warnings = [
      ...(Array.isArray(rep.warnings) ? rep.warnings : []),
      ...(Array.isArray(rep.zellij_warnings) ? rep.zellij_warnings.map((w) => `[zellij] ${w}`) : []),
    ];

    reportSection = h('div', { class: 'backup-modal-report stack-sm' },
      h('div', { class: 'backup-report-head' },
        h('div', { class: 'row', style: 'gap:6px;flex-wrap:wrap' },
          span(`tag ${rep.dry_run ? 'soft-blue' : 'soft-green'}`, rep.dry_run ? L('恢复预览 (Dry Run)', 'Dry Run Preview') : L('恢复结果', 'Restore Result')),
          span('tag tabular', L(`${rep.restored_windows || 0} 窗口 / ${rep.restored_panes || 0} 窗格`, `${rep.restored_windows || 0} win / ${rep.restored_panes || 0} panes`)),
          span('tag tabular', L(`${resumedAgents.length} 个 Agent`, `${resumedAgents.length} agent(s)`))),
        rep.snapshot_path ? h('code', { class: 'backup-modal-path' }, rep.snapshot_path) : null),
      kvGrid([
        [L('已恢复会话', 'Restored sessions'), restoredSess.length ? h('code', null, restoredSess.join(', ')) : span('muted', '—')],
        skippedSess.length ? [L('已跳过（已存在）', 'Skipped (existing)'), h('code', null, skippedSess.join(', '))] : null,
        restoredZj.length ? [L('已恢复 Zellij', 'Restored Zellij'), h('code', null, restoredZj.join(', '))] : null,
        skippedZj.length ? [L('已跳过 Zellij', 'Skipped Zellij'), h('code', null, skippedZj.join(', '))] : null,
      ].filter(Boolean)),
      resumedAgents.length
        ? h('div', { class: 'backup-agent-list' },
          resumedAgents.map((a) => h('div', { class: 'backup-agent-row' },
            h('div', { class: 'backup-agent-top' },
              h('div', { class: 'row', style: 'gap:6px;min-width:0;flex-wrap:wrap' },
                agentTag(a.agent),
                h('strong', { style: 'font-size:12.5px' }, `${a.session_name}:${a.window_name}`),
                a.pane_id ? h('code', null, a.pane_id) : null),
              a.restored_suspended
                ? span('tag soft-plum', L('[休眠占位]', '[Suspended]'))
                : span('tag soft-green', L('[立即拉起]', '[Active]'))),
            a.command ? h('code', { class: 'backup-agent-cmd' }, a.command) : null)))
        : h('div', { class: 'muted', style: 'font-size:12px' }, L('本次操作未包含需恢复的 Agent 会话。', 'No agent sessions queued for resume.')),
      warnings.length
        ? h('div', { class: 'callout warn stack-xs' }, warnings.map((w) => h('div', { style: 'font-size:12px;word-break:break-word' }, `⚠ ${w}`)))
        : null);
  }

  return h('div', { class: 'modal-shell backup-modal' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('div', { class: 'row', style: 'gap:8px;min-width:0;flex-wrap:wrap' },
        h('h3', null, L('备份快照与重启恢复', 'Backup & Reboot Restore')),
        span('tag', hName)),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      hostPills,
      hostCard,
      offlineWarn,
      metricsGrid,
      readinessBox,
      quickActions,
      restoreControls,
      reportSection),
    h('div', { class: 'modal-foot' },
      btn(L('刷新状态', 'Refresh'), {
        cls: 'ghost',
        busyKey: `backups-list:${hid}`,
        onclick: () => {
          loadHostBackupsStatus({ silent: true });
          listHostBackupsApi(hid, { silent: false });
        },
      }),
      btn(L('关闭', 'Close'), { cls: 'primary', onclick: closeModal })));
}

let spawnCtrl = null;

function refreshSpawnModalInPlace() {
  const d = $('#modal');
  if (UI.modal === 'spawn' && d?.open && lastModalKey === 'spawn' && spawnCtrl?.root?.isConnected) {
    spawnCtrl.patch(buildSpawnModalContext());
  } else {
    APP.rerender();
  }
}

function availableAgentsSetForHost(hostId) {
  const hr = hostRecord(hostId);
  const avail = Array.isArray(hr?.available_agents) ? hr.available_agents : [];
  if (!avail.length) return null;
  return new Set(avail.map((a) => String(a || '').trim().toLowerCase()).filter(Boolean));
}

function spawnableAgentsForHost(hostId) {
  const availSet = availableAgentsSetForHost(hostId);
  const all = allSpawnableAgents();
  if (!availSet) return all;
  const filtered = all.filter((a) => !AGENTS.includes(a) || availSet.has(a));
  return filtered.length ? filtered : all;
}

function syncSourceHostsForTarget(targetHost, targetHostRec) {
  const hosts = sortedHosts();
  if (targetHost === 'local') {
    return hosts.filter((h) => h && h.id !== 'local' && h.has_ssh_target === true);
  }
  if (targetHostRec?.has_ssh_target === true) {
    const localRec = hostRecord('local') || { id: 'local', display_name: hostDisplayName('local') };
    return [localRec];
  }
  return [];
}

function rankedHostWorkspaces(targetWsHost = 'local') {
  const wsHost = (targetWsHost && String(targetWsHost).trim()) || 'local';
  const cur = currentSession();
  const curHostDir = cur && hostOf(cur) === wsHost ? String(cur.git_root || cur.cwd || '').trim() : '';
  const curHostGroup = cur && hostOf(cur) === wsHost ? tmuxGroupOf(cur) : '';
  const cleanGrp = (g) => (g && g !== NON_TMUX_GROUP && g !== 'tmux' ? g : '');

  const projBest = new Map();
  const groupBest = new Map();
  const scoreState = (s) => {
    if (s.state === 'ended') return 0;
    if (s.state === 'suspended') return 1;
    return 2;
  };
  for (const s of S.sessions.values()) {
    if (s.is_subagent || hostOf(s) !== wsHost) continue;
    const dir = String(s.git_root || s.cwd || '').trim();
    const grp = cleanGrp(tmuxGroupOf(s));
    const stTier = scoreState(s);
    const ts = Number(s.last_event_ms || s.state_since_ms || 0);
    const isCur = Boolean(cur && s.session_id === cur.session_id);
    const rank = (isCur ? 3 : stTier) * 1e14 + ts;
    if (dir) {
      const prev = projBest.get(dir);
      if (!prev || rank > prev.rank || (grp && !prev.group && stTier >= prev.stTier)) {
        projBest.set(dir, {
          dir,
          group: grp || prev?.group || '',
          rank: prev ? Math.max(prev.rank, rank) : rank,
          stTier: prev ? Math.max(prev.stTier, stTier) : stTier,
        });
      }
    }
    if (grp) {
      const prevG = groupBest.get(grp);
      if (!prevG || rank > prevG) groupBest.set(grp, rank);
    }
  }
  if (wsHost === 'local') {
    for (const p of S.pipelines.values()) {
      const dir = String(p.project?.root || '').trim();
      if (dir && !projBest.has(dir)) {
        projBest.set(dir, { dir, group: '', rank: 0, stTier: 0 });
      }
    }
  }

  const orderedProjs = [...projBest.values()]
    .sort((a, b) => b.rank - a.rank)
    .map((x) => x.dir);
  const projectGroupMap = new Map();
  for (const x of projBest.values()) {
    if (x.group) projectGroupMap.set(x.dir, x.group);
  }
  const orderedGroups = [...new Set([
    ...(cleanGrp(curHostGroup) ? [cleanGrp(curHostGroup)] : []),
    ...[...groupBest.entries()].sort((a, b) => b[1] - a[1]).map(([g]) => g),
    DEFAULT_TMUX_SESSION,
  ])];
  const curGrp = cleanGrp(curHostGroup) || orderedGroups[0] || DEFAULT_TMUX_SESSION;
  return {
    projects: orderedProjs,
    projectGroupMap,
    groups: orderedGroups,
    defaultProject: curHostDir || orderedProjs[0] || '',
    defaultGroup: curGrp,
  };
}

function syncSelectOptionsInPlace(selEl, opts, value) {
  if (!selEl) return;
  const sig = opts.map(([v, l]) => `${v}\u0000${l}`).join('\u0001');
  if (selEl.dataset.optsSig !== sig) {
    selEl.dataset.optsSig = sig;
    selEl.replaceChildren(...opts.map(([v, l]) => h('option', { value: v }, l)));
  }
  const want = String(value ?? '');
  if (selEl.value !== want) selEl.value = want;
}

function buildSpawnModalContext() {
  const hasMultiHosts = S.hosts.size > 1;
  const prefs = loadSpawnPrefs();
  let agent = draft('sp:agent', prefs.last_agent || 'claude');
  const prevDraftHost = UI.drafts.get('sp:host');
  const targetHost = resolveSpawnTargetHost(agent);
  if (prevDraftHost !== targetHost) {
    if (UI.drafts.get('sp:hostManual') === '1' && prevDraftHost && !isHostAllowedForAgent(agent, prevDraftHost)) {
      UI.drafts.delete('sp:hostManual');
    }
    UI.drafts.set('sp:host', targetHost);
  }
  const availableAgents = spawnableAgentsForHost(targetHost);
  if (!availableAgents.includes(agent) && availableAgents.length) {
    agent = availableAgents[0];
    UI.drafts.set('sp:agent', agent);
  }
  const policy = agentPolicyOf(agent);
  const allowedHosts = allowedHostsForAgent(agent);
  const isRemote = isRemoteHost(targetHost);
  const targetHostRec = hostRecord(targetHost);
  const targetHostStatus = targetHostRec?.status || 'online';
  const targetOffline = isRemote && targetHostStatus === 'offline';
  const targetDegraded = isRemote && targetHostStatus === 'degraded';
  const projects = knownProjects(targetHost);
  const syncSources = syncSourceHostsForTarget(targetHost, targetHostRec);
  const syncCapable = syncSources.length > 0;
  const rawSyncMode = UI.drafts.get('sp:syncMode');
  const rawSyncHost = UI.drafts.get('sp:syncHost') || '';
  const syncMode = syncCapable && rawSyncMode === 'sync' ? 'sync' : 'native';
  const syncHost = syncMode === 'sync'
    ? (syncSources.some((h) => h.id === rawSyncHost) ? rawSyncHost : syncSources[0].id)
    : '';
  if (syncMode === 'sync' && UI.drafts.get('sp:syncHost') !== syncHost) {
    UI.drafts.set('sp:syncHost', syncHost);
  }
  const syncWs = rankedHostWorkspaces(syncHost || (isRemote ? 'local' : targetHost));
  const syncProjects = syncWs.projects;
  const syncGroups = [...new Set([
    ...syncWs.groups,
    ...(draft('sp:wsGroup') && draft('sp:wsGroup') !== '__custom__' ? [draft('sp:wsGroup').trim()] : []),
  ])].filter(Boolean);
  const mInfo = modelsForAgent(agent, targetHost);
  const selKey = `sp:modelSel:${agent}`;
  const effKey = `sp:effort:${agent}`;
  const speedKey = `sp:speed:${agent}`;
  const permKey = `sp:permMode:${agent}`;
  if (!UI.drafts.has(selKey)) hydrateSpawnAgent(agent, prefs, targetHost);
  const curSel = UI.drafts.get(selKey) || mInfo.default;
  const isAgyOrch = agent === 'agy' && isAgyOrchestratorModel(curSel);
  const effs = effortsForModel(mInfo, curSel);
  const fixedEffort = effs.length === 0;
  let curEff = UI.drafts.get(effKey) || mInfo.default_effort;
  if (!fixedEffort && !effs.includes(curEff)) {
    curEff = effs.includes(mInfo.default_effort) ? mInfo.default_effort : effs[0];
    UI.drafts.set(effKey, curEff);
  }
  let orchPlannerModel = '';
  let orchPlannerEff = '';
  let orchExecModel = '';
  let orchExecEff = '';
  if (agent === 'agy') {
    if (!UI.drafts.has('sp:orchPlannerModel')) hydrateSpawnAgent('agy', prefs, targetHost);
    const nonOrch = mInfo.models.filter((m) => !isAgyOrchestratorModel(m.id));
    const defOrch = mInfo.default_orchestrator || {};
    const fallbackExec = defaultAgyOrchestratorExecModel(nonOrch, defOrch);
    const normOrchRole = (mKey, eKey, fbM, fbE) => {
      const mRaw = UI.drafts.get(mKey) || fbM;
      const mValid = nonOrch.some((m) => m.id === mRaw)
        ? mRaw
        : (nonOrch.some((m) => m.id === fbM) ? fbM : (nonOrch[0]?.id || fbM));
      if (UI.drafts.get(mKey) !== mValid) UI.drafts.set(mKey, mValid);
      const roleEffs = effortsForModel(mInfo, mValid);
      const eRaw = UI.drafts.get(eKey) || fbE;
      const eValid = roleEffs.includes(eRaw) ? eRaw : (roleEffs.includes(fbE) ? fbE : (roleEffs[0] || 'high'));
      if (UI.drafts.get(eKey) !== eValid) UI.drafts.set(eKey, eValid);
      return [mValid, eValid];
    };
    [orchPlannerModel, orchPlannerEff] = normOrchRole('sp:orchPlannerModel', 'sp:orchPlannerEff', defOrch.planner_model || 'gemini-4-neon', defOrch.planner_effort || 'xhigh');
    [orchExecModel, orchExecEff] = normOrchRole('sp:orchExecModel', 'sp:orchExecEff', fallbackExec, defOrch.executor_effort || 'high');
  }
  const speedTiers = agent === 'codex' ? speedTiersForModel(mInfo, curSel) : [];
  let curSpeed = agent === 'codex'
    ? (UI.drafts.get(speedKey) || mInfo.default_speed_tier || 'default')
    : '';
  if (agent === 'codex' && !speedTiers.includes(curSpeed)) {
    curSpeed = speedTiers.includes('fast') && curSpeed === 'ultrafast' ? 'fast' : 'default';
    UI.drafts.set(speedKey, curSpeed);
  }
  let curPerm = agent === 'dsh'
    ? normalizeDshPermissionMode(UI.drafts.get(permKey) || prefs.by_agent?.dsh?.permission_mode)
    : '';
  if (agent === 'dsh' && UI.drafts.get(permKey) !== curPerm) {
    UI.drafts.set(permKey, curPerm);
  }
  const cachedHostSessions = S.tmuxSessionsByHost.get(targetHost)
    || (!isRemote ? S.tmuxSessions : null);
  const activeSessionGroups = (cachedHostSessions && cachedHostSessions.length)
    ? cachedHostSessions
    : [...S.sessions.values()]
      .filter((s) => s.state !== 'ended' && isTmuxSession(s) && hostOf(s) === targetHost)
      .map((s) => tmuxGroupOf(s))
      .filter((g) => g && g !== NON_TMUX_GROUP && g !== 'tmux');
  const sessionCandidates = [...new Set([DEFAULT_TMUX_SESSION, ...activeSessionGroups])];
  const loadingSessions = isTmuxSessionsLoading(targetHost);
  return {
    hasMultiHosts,
    targetHost,
    isRemote,
    targetHostRec,
    targetHostStatus,
    targetOffline,
    targetDegraded,
    projects,
    availableAgents,
    syncSources,
    syncHost,
    syncProjects,
    syncProjectGroupMap: syncWs.projectGroupMap,
    syncDefaultProject: syncWs.defaultProject,
    syncDefaultGroup: syncWs.defaultGroup,
    syncGroups,
    syncCapable,
    syncMode,
    agent,
    policy,
    allowedHosts,
    mInfo,
    selKey,
    effKey,
    speedKey,
    permKey,
    curSel,
    effs,
    fixedEffort,
    isAgyOrch,
    curEff,
    orchPlannerModel,
    orchPlannerEff,
    orchExecModel,
    orchExecEff,
    speedTiers,
    curSpeed,
    curPerm,
    sessionCandidates,
    loadingSessions,
  };
}

function renderCodexDoctorStrip(hostId = 'local') {
  const hid = String(hostId || 'local').trim() || 'local';
  const doc = S.codexDoctorByHost.get(hid);
  const loading = S.codexDoctorLoading.has(hid);
  if (!loading && !isCodexDoctorFresh(hid)) {
    queueMicrotask(() => loadCodexDoctor(hid));
  }
  if (loading && !doc) {
    return h('div', { class: 'codex-doc-strip is-loading' },
      span('muted', L('正在检查 Codex 集成状态…', 'Checking Codex integration…')));
  }
  if (!doc) return null;
  const issues = (doc.findings || []).filter((f) => f.level === 'warn' || f.level === 'error');
  if (doc.ok && !issues.length) {
    return h('div', { class: 'codex-doc-strip is-ok' },
      h('span', { class: 'codex-doc-msg' },
        L('✓ Codex 集成诊断正常（hooks / trust / MCP env_vars）', '✓ Codex diagnostics healthy (hooks / trust / MCP env_vars)')),
      btn(L('重检', 'Recheck'), {
        cls: 'ghost xs',
        disabled: loading,
        onclick: () => loadCodexDoctor(hid, { force: true }),
      }));
  }
  const fixCmd = doc.fix_cmd || 'starfane install --agent codex';
  return h('div', { class: `codex-doc-strip ${doc.errors ? 'is-err' : 'is-warn'}` },
    h('div', { class: 'codex-doc-head' },
      h('strong', null, L(
        `Codex 集成提示（${issues.length || 1} 项待注意）`,
        `Codex Diagnostics (${issues.length || 1} issue${issues.length === 1 ? '' : 's'})`,
      )),
      h('div', { class: 'row-nowrap', style: 'gap:6px' },
        btn(L('复制修复命令', 'Copy fix cmd'), {
          cls: 'xs',
          onclick: () => copyText(fixCmd, L('已复制修复命令', 'Copied fix command')),
        }),
        btn(L('重检', 'Recheck'), {
          cls: 'ghost xs',
          disabled: loading,
          onclick: () => loadCodexDoctor(hid, { force: true }),
        }))),
    doc.error
      ? h('div', { class: 'codex-doc-line' }, doc.error)
      : h('ul', { class: 'codex-doc-list' },
        ...issues.slice(0, 4).map((f) => h('li', null,
          span('mono', f.id),
          ' — ',
          f.message,
          f.fix_hint ? h('div', { class: 'muted', style: 'font-size:11px' }, f.fix_hint) : null))));
}

function createSpawnModalView() {
  const dlId = 'sp-projects';
  const localDlId = 'sp-local-projects';
  const sessDlId = 'sp-sessions';
  const dlProj = h('datalist', { id: dlId });
  const dlLocal = h('datalist', { id: localDlId });
  const dlSess = h('datalist', { id: sessDlId });

  const hostLbl = h('label', { class: 'lbl', style: 'margin:0' });
  const hostChipsWrap = h('div', { class: 'chips sp-host-chips' });
  const hostWarnSlot = h('div', { class: 'stack-xs ws-hidden' });
  const hostBlock = h('div', { class: 'stack-xs ws-hidden' }, hostLbl, hostChipsWrap, hostWarnSlot);

  const agentLbl = h('label', { class: 'lbl' });
  const agentChipsWrap = h('div', { class: 'chips' });
  const agentBlock = h('div', null, agentLbl, agentChipsWrap);

  const modelLbl = h('label', { class: 'lbl', style: 'margin:0' });
  const modelRefreshBtn = h('button', {
    type: 'button',
    class: 'btn ghost xs',
    style: 'padding:1px 6px;font-size:11px',
    title: L('从目标主机重新拉取最新可用模型列表', 'Refresh available models from target host'),
    onclick: () => loadModels(latestCtx.targetHost, { force: true }),
  }, '↻');
  const modelLblRow = h('div', { class: 'row', style: 'justify-content:space-between;align-items:center;gap:6px' }, modelLbl, modelRefreshBtn);
  const modelSel = h('select', { class: 'inp', style: 'width:100%' });
  const customModelInp = field('sp:modelCustom', { class: 'inp sm mono ws-hidden', autocomplete: 'off' });
  const effortLbl = h('label', { class: 'lbl', style: 'margin:0' });
  const effortSel = h('select', { class: 'inp', style: 'width:100%' });
  const modelEffortGrid = h('div', { class: 'opt-grid' },
    h('div', { class: 'stack-xs' }, modelLblRow, modelSel, customModelInp),
    h('div', { class: 'stack-xs' }, effortLbl, effortSel));

  const speedSlot = h('div', { class: 'ws-hidden' });
  const workspaceSlot = h('div');
  const tmuxSlot = h('div');
  const promptLbl = h('label', { class: 'lbl' });
  const promptTa = attachModalAutoGrow(field('sp:prompt', { tag: 'textarea', rows: 3, class: 'inp modal-autogrow-ta' }));
  const promptBlock = h('div', null, promptLbl, promptTa);
  const codexHistorySlot = h('div', { class: 'ws-hidden stack-sm' });
  const spawnErrSlot = h('div', { class: 'spawn-err-slot ws-hidden' });

  const headTitle = h('h3', null);
  const headTabs = h('div', { class: 'view-seg spawn-head-tabs', role: 'tablist' });
  const closeBtnEl = btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal });
  const cancelBtnEl = btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeModal });
  const submitBtnEl = h('button', { type: 'button', class: 'btn primary' });

  const root = h('div', { class: 'modal-shell spawn-modal-shell' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('div', { class: 'row', style: 'gap:10px;flex-wrap:wrap;min-width:0' }, headTitle, headTabs),
      closeBtnEl),
    h('div', { class: 'modal-body stack' },
      dlProj,
      dlLocal,
      dlSess,
      hostBlock,
      agentBlock,
      modelEffortGrid,
      speedSlot,
      workspaceSlot,
      tmuxSlot,
      promptBlock,
      codexHistorySlot),
    spawnErrSlot,
    h('div', { class: 'modal-foot' }, cancelBtnEl, submitBtnEl));

  let latestCtx = buildSpawnModalContext();
  const persistCurrent = (ag, mSel, eSel, sSel, pSel, orchSel) => {
    const modelVal = mSel === '__custom__' ? draft('sp:modelCustom').trim() : String(mSel || '').trim();
    const patch = { model: modelVal || undefined, effort: eSel || '' };
    if (ag === 'codex' && sSel !== undefined) patch.speed_tier = sSel || 'default';
    if (ag === 'dsh' && pSel !== undefined) patch.permission_mode = normalizeDshPermissionMode(pSel);
    if (ag === 'agy' && orchSel) patch.orchestrator = orchSel;
    saveSpawnPrefs(ag, patch);
  };
  customModelInp.addEventListener('input', () => {
    persistCurrent(latestCtx.agent, '__custom__', latestCtx.fixedEffort ? '' : latestCtx.curEff);
  });

  modelSel.addEventListener('change', () => {
    const c = latestCtx;
    const nextModel = modelSel.value;
    UI.drafts.set(c.selKey, nextModel);
    const nextEffs = effortsForModel(c.mInfo, nextModel);
    let nextEff = UI.drafts.get(c.effKey) || c.mInfo.default_effort;
    if (!nextEffs.length) nextEff = '';
    else if (!nextEffs.includes(nextEff)) nextEff = nextEffs.includes(c.mInfo.default_effort) ? c.mInfo.default_effort : nextEffs[0];
    UI.drafts.set(c.effKey, nextEff);
    let nextSpeed;
    if (c.agent === 'codex') {
      const nextTiers = speedTiersForModel(c.mInfo, nextModel);
      nextSpeed = UI.drafts.get(c.speedKey) || c.mInfo.default_speed_tier || 'default';
      if (!nextTiers.includes(nextSpeed)) nextSpeed = nextTiers.includes('fast') && nextSpeed === 'ultrafast' ? 'fast' : 'default';
      UI.drafts.set(c.speedKey, nextSpeed);
    }
    persistCurrent(c.agent, nextModel, nextEff, nextSpeed, undefined, (c.agent === 'agy' && isAgyOrchModelValue(nextModel)) ? {
      planner_model: UI.drafts.get('sp:orchPlannerModel') || c.orchPlannerModel,
      planner_effort: UI.drafts.get('sp:orchPlannerEff') || c.orchPlannerEff,
      executor_model: UI.drafts.get('sp:orchExecModel') || c.orchExecModel,
      executor_effort: UI.drafts.get('sp:orchExecEff') || c.orchExecEff,
    } : undefined);
    refreshSpawnModalInPlace();
  });

  effortSel.addEventListener('change', () => {
    const c = latestCtx;
    UI.drafts.set(c.effKey, effortSel.value);
    persistCurrent(c.agent, c.curSel, effortSel.value, c.agent === 'codex' ? c.curSpeed : undefined);
    if (c.agent === 'codex') refreshSpawnModalInPlace();
  });

  const readWsGroup = () => {
    const sel = draft('sp:wsGroup').trim();
    if (sel === '__custom__') return draft('sp:wsGroupCustom').trim();
    return sel;
  };

  const create = async (forceCreateDir = false) => {
    const busyKey = 'spawn-sess';
    if (UI.busy.has(busyKey)) return undefined;
    const ag = draft('sp:agent', 'claude');
    const chosenHost = S.hosts.size > 1 ? resolveSpawnTargetHost(ag) : 'local';
    const effHost = chosenHost && S.hosts.has(chosenHost) ? chosenHost : 'local';
    if (!isHostAllowedForAgent(ag, effHost)) {
      const msg = L(
        `主机「${hostDisplayName(effHost)}」已被 [agents.${ag}].allowed_hosts 禁用`,
        `Host "${hostDisplayName(effHost)}" is disabled by [agents.${ag}].allowed_hosts`,
      );
      UI.spawnErr = msg;
      UI.spawnMissingDir = null;
      toast(msg, 'err');
      refreshSpawnModalInPlace();
      return undefined;
    }
    const remoteHost = isRemoteHost(effHost);
    const effHostRec = hostRecord(effHost);
    if (remoteHost && effHostRec?.status === 'offline') {
      const msg = L(`目标主机「${hostDisplayName(effHost)}」当前离线，请先重连`, `Target host "${hostDisplayName(effHost)}" is offline — reconnect first`);
      UI.spawnErr = msg;
      UI.spawnMissingDir = null;
      toast(msg, 'err');
      refreshSpawnModalInPlace();
      return undefined;
    }
    const availSet = availableAgentsSetForHost(effHost);
    if (availSet && AGENTS.includes(ag) && !availSet.has(ag)) {
      const msg = L(
        `主机「${hostDisplayName(effHost)}」未安装 ${ag}，请切换其他 Agent`,
        `Agent "${ag}" is not installed on host "${hostDisplayName(effHost)}"`,
      );
      UI.spawnErr = msg;
      UI.spawnMissingDir = null;
      toast(msg, 'err');
      refreshSpawnModalInPlace();
      return undefined;
    }
    const syncHostsForEff = syncSourceHostsForTarget(effHost, effHostRec);
    const useWorkspaceSync = Boolean(syncHostsForEff.length > 0 && draft('sp:syncMode') === 'sync');
    const syncSourceHost = useWorkspaceSync
      ? (syncHostsForEff.some((h) => h.id === draft('sp:syncHost')) ? draft('sp:syncHost') : syncHostsForEff[0].id)
      : '';
    const syncSourceDir = useWorkspaceSync ? draft('sp:syncLocalDir').trim() : '';
    if (useWorkspaceSync && !syncSourceDir) {
      const msg = L(
        `请选择或填写需要双向同步的 ${hostDisplayName(syncSourceHost)} 工作区目录`,
        `Choose or enter a workspace directory on ${hostDisplayName(syncSourceHost)} to sync`,
      );
      UI.spawnErr = msg;
      UI.spawnMissingDir = null;
      toast(msg, 'err');
      refreshSpawnModalInPlace();
      return undefined;
    }
    if (useWorkspaceSync && S.sync?.available !== true) {
      const msg = L(
        '本机未检测到 Mutagen，无法开启双向同步；请先安装：brew install mutagen-io/mutagen/mutagen',
        'Mutagen is unavailable on Hub; install with: brew install mutagen-io/mutagen/mutagen',
      );
      UI.spawnErr = msg;
      UI.spawnMissingDir = null;
      toast(msg, 'err');
      refreshSpawnModalInPlace();
      return undefined;
    }
    const wantCreateDir = Boolean(!useWorkspaceSync && (forceCreateDir || UI.drafts.get('sp:createDir') === '1'));
    UI.spawnErr = '';
    UI.spawnMissingDir = null;
    UI.busy.add(busyKey);
    refreshSpawnModalInPlace();
    try {
      const info = modelsForAgent(ag, effHost);
      const picked = UI.drafts.get(`sp:modelSel:${ag}`) || info.default;
      const model = picked === '__custom__' ? draft('sp:modelCustom').trim() : String(picked || '').trim();
      const availEffs = effortsForModel(info, picked);
      const pickedEff = availEffs.length ? (UI.drafts.get(`sp:effort:${ag}`) || info.default_effort || availEffs[0]) : '';
      const rawSpeed = ag === 'codex' ? (UI.drafts.get(`sp:speed:${ag}`) || info.default_speed_tier || 'default') : '';
      const serviceTier = rawSpeed === 'fast' ? 'priority' : rawSpeed;
      const permMode = ag === 'dsh'
        ? normalizeDshPermissionMode(UI.drafts.get(`sp:permMode:${ag}`) || loadSpawnPrefs().by_agent?.dsh?.permission_mode)
        : '';
      const agyNonOrch = ag === 'agy' ? (info.models || []).filter((m) => !isAgyOrchestratorModel(m.id)) : [];
      const agyOrch = (ag === 'agy' && isAgyOrchModelValue(model))
        ? {
          planner_model: UI.drafts.get('sp:orchPlannerModel') || info.default_orchestrator?.planner_model || 'gemini-4-neon',
          planner_effort: UI.drafts.get('sp:orchPlannerEff') || info.default_orchestrator?.planner_effort || 'xhigh',
          executor_model: UI.drafts.get('sp:orchExecModel') || defaultAgyOrchestratorExecModel(agyNonOrch, info.default_orchestrator),
          executor_effort: UI.drafts.get('sp:orchExecEff') || info.default_orchestrator?.executor_effort || 'high',
        }
        : undefined;
      const proj = draft('sp:dir', '').trim();
      const wsGroup = useWorkspaceSync ? readWsGroup() : '';
      const tmuxSess = draft('sp:session').trim();
      const codexSandbox = ag === 'codex' ? (UI.drafts.get('sp:codexSandbox') || '').trim() : '';
      const codexApproval = ag === 'codex' ? (UI.drafts.get('sp:codexApproval') || '').trim() : '';
      const codexWebSearch = ag === 'codex' && UI.drafts.get('sp:codexSearch') === '1';
      const payload = {
        agent: ag,
        host_id: effHost,
        project_root: proj || undefined,
        tmux_session: tmuxSess || undefined,
        model: model || undefined,
        effort: pickedEff || undefined,
        service_tier: ag === 'codex' && serviceTier ? serviceTier : undefined,
        agy_orchestrator: agyOrch,
        permission_mode: ag === 'dsh' && permMode ? permMode : undefined,
        codex_sandbox: codexSandbox || undefined,
        codex_approval: codexApproval || undefined,
        codex_web_search: codexWebSearch || undefined,
        name: draft('sp:name').trim() || undefined,
        prompt: draft('sp:prompt').trim() || undefined,
        create_dir: wantCreateDir || undefined,
        sync_local_dir: (useWorkspaceSync && remoteHost) ? syncSourceDir : undefined,
        sync_remote_dir: (useWorkspaceSync && !remoteHost) ? syncSourceDir : undefined,
        workspace_host: useWorkspaceSync ? syncSourceHost : undefined,
        workspace_group: useWorkspaceSync ? (wsGroup || tmuxSess || undefined) : undefined,
      };
      const r = await api('POST', '/api/sessions/spawn', payload);
      saveSpawnPrefs(ag, {
        model: model || undefined,
        effort: pickedEff || '',
        ...(ag === 'codex' ? { speed_tier: rawSpeed || 'default' } : {}),
        ...(ag === 'dsh' ? { permission_mode: permMode } : {}),
        ...(agyOrch ? { orchestrator: agyOrch } : {}),
      });
      ['sp:dir', 'sp:createDir', 'sp:session', 'sp:sessionSel', 'sp:sessionCustom', 'sp:name', 'sp:prompt', 'sp:host', 'sp:hostManual', 'sp:syncMode', 'sp:syncHost', 'sp:syncLocalDir', 'sp:wsGroup', 'sp:wsGroupCustom', 'sp:wsGroupManual'].forEach((k) => UI.drafts.delete(k));
      UI.spawnMissingDir = null;
      UI.spawnErr = '';
      UI.modal = null;
      spawnCtrl = null;
      if (r?.sync && S.sync?.available) {
        const rest = (S.sync.syncs || []).filter((x) => x && x.id !== r.sync.id);
        S.sync = { ...S.sync, syncs: [...rest, r.sync] };
      }
      await loadAll();
      if (r?.session_id) APP.openSession(r.session_id);
      const tgt = r?.tmux_target || r?.pane_id || '';
      const hid = r?.host_id || (remoteHost ? effHost : 'local');
      toast(hid && hid !== 'local'
        ? (r?.sync
          ? L(`已在 ${hostDisplayName(hid)} 启动工作区同步会话 ${tgt}`, `Started synced session ${tgt} on ${hostDisplayName(hid)}`)
          : L(`已在 ${hostDisplayName(hid)} 新建会话 ${tgt}`, `Created session ${tgt} on ${hostDisplayName(hid)}`))
        : L(`已在 tmux 新建会话 ${tgt}`, `Created tmux session ${tgt}`), 'ok');
      if (r?.sync_warning) {
        toast(
          L(`会话已创建（后台继续首轮同步）：${r.sync_warning}`, `Session created (initial sync continuing): ${r.sync_warning}`),
          'warn',
        );
      } else if (r?.sync_error) {
        toast(
          L(`会话已创建，但双向同步绑定失败：${r.sync_error}`, `Session created, but Mutagen sync failed: ${r.sync_error}`),
          'warn',
        );
      }
      return r;
    } catch (e) {
      const m = !wantCreateDir && e instanceof ApiError && e.status === 400
        ? (e.message || '').match(/working directory does not exist(?: on [^:]+)?:\s*(.+)$/i)
        : null;
      if (m) {
        UI.spawnMissingDir = { path: m[1].trim(), hostId: effHost };
        UI.spawnErr = '';
        refreshSpawnModalInPlace();
        return undefined;
      }
      const msg = errText(e);
      UI.spawnErr = msg;
      UI.spawnMissingDir = null;
      if (UI.modal !== 'spawn') toast(msg, 'err');
      refreshSpawnModalInPlace();
      return undefined;
    } finally {
      UI.busy.delete(busyKey);
      if (UI.modal === 'spawn') refreshSpawnModalInPlace();
      else APP.schedule();
    }
  };
  submitBtnEl.addEventListener('click', () => create(false));

  const baseFolderName = (p) => {
    const clean = String(p || '').trim().replace(/\/+$/, '');
    if (!clean) return '';
    const idx = clean.lastIndexOf('/');
    return idx >= 0 ? clean.slice(idx + 1) : clean;
  };

  let sigs = {
    lang: '',
    hostsIds: '',
    hostWarn: '',
    agentsIds: '',
    speed: '',
    ws: '',
    tmux: '',
    lists: '',
  };
  let agentBtns = new Map();
  let hostBtns = new Map();

  const patch = (ctx) => {
    latestCtx = ctx;
    const lang = getLang();
    if (sigs.lang !== lang) {
      sigs.lang = lang;
      headTitle.textContent = L('新建交互会话', 'New Interactive Session');
      closeBtnEl.textContent = L('关闭', 'Close');
      cancelBtnEl.textContent = L('取消', 'Cancel');
      hostLbl.textContent = L('运行算力主机（Run on）', 'Compute Host (Run on)');
      agentLbl.textContent = L('选择 Agent', 'Agent');
      modelLbl.textContent = L('模型', 'Model');
      effortLbl.textContent = L('思考强度', 'Effort');
      customModelInp.placeholder = L('输入自定义模型 ID…', 'Enter custom model ID…');
      promptLbl.textContent = L('首条消息（选填）', 'Initial prompt (optional)');
      promptTa.placeholder = L('留空则仅打开干净的交互式会话…', 'Leave blank to open a fresh interactive session…');
    }

    const listKey = `${ctx.projects.join('\u0001')}\u0002${ctx.syncProjects.join('\u0001')}\u0002${ctx.sessionCandidates.join('\u0001')}`;
    if (sigs.lists !== listKey) {
      sigs.lists = listKey;
      dlProj.replaceChildren(...ctx.projects.map((p) => h('option', { value: p })));
      dlLocal.replaceChildren(...ctx.syncProjects.map((p) => h('option', { value: p })));
      dlSess.replaceChildren(...ctx.sessionCandidates.map((s) => h('option', { value: s })));
    }

    // 1. Host chips — persistent button nodes so clicks never drop!
    hostBlock.classList.toggle('ws-hidden', !ctx.hasMultiHosts);
    if (ctx.hasMultiHosts) {
      const hostsList = sortedHosts();
      const hostsIds = hostsList.map((hr) => hr.id).join(',');
      if (sigs.hostsIds !== hostsIds) {
        sigs.hostsIds = hostsIds;
        hostBtns = new Map();
        hostChipsWrap.replaceChildren(...hostsList.map((hr) => {
          const dot = h('i', { class: 'dot' });
          const nameEl = h('span', null, hostDisplayName(hr.id));
          const rttEl = span('sp-host-rtt tabular ws-hidden', '');
          const b = h('button', {
            type: 'button',
            class: 'chip sp-host-chip',
            'data-sp-host': hr.id,
            onclick: () => {
              const cur = latestCtx;
              const isAllw = cur.allowedHosts.length === 0 || cur.allowedHosts.includes(hr.id);
              if (!isAllw || hr.id === cur.targetHost) return;
              if (draft('sp:dir').trim()) UI.drafts.delete('sp:dir');
              UI.drafts.delete('sp:syncMode');
              UI.drafts.delete('sp:syncHost');
              UI.drafts.delete('sp:syncLocalDir');
              UI.drafts.set('sp:host', hr.id);
              UI.drafts.set('sp:hostManual', '1');
              UI.spawnMissingDir = null;
              UI.spawnErr = '';
              loadModels(hr.id);
              loadTmuxSessions(hr.id);
              const nextAvail = spawnableAgentsForHost(hr.id);
              const effAg = (!nextAvail.includes(cur.agent) && nextAvail.length) ? nextAvail[0] : cur.agent;
              if (effAg === 'codex') loadCodexDoctor(hr.id, { force: true });
              refreshSpawnModalInPlace();
            },
          }, dot, nameEl, rttEl);
          hostBtns.set(hr.id, { b, dot, nameEl, rttEl });
          return b;
        }));
      }
      for (const hr of hostsList) {
        const entry = hostBtns.get(hr.id);
        if (!entry) continue;
        const st = hr.status || 'online';
        const allowed = ctx.allowedHosts.length === 0 || ctx.allowedHosts.includes(hr.id);
        const selected = allowed && ctx.targetHost === hr.id;
        const lat = hostLatencyInfo(hr.id, hr);
        const rttLabel = lat.show ? fmtRtt(lat.rttMs) : '';
        const syncLabel = hr.id !== 'local' && st !== 'offline' && isFin(hr.sync_ms) && hr.sync_ms >= 0
          ? L(`同步 ${fmtRtt(hr.sync_ms)}`, `Sync ${fmtRtt(hr.sync_ms)}`)
          : '';
        const autoSuspHint = hr.auto_suspend_idle_mins > 0
          ? L(`闲置 ${hr.auto_suspend_idle_mins}m 自动休眠`, `Auto-suspend ${hr.auto_suspend_idle_mins}m idle`)
          : '';
        const disallowedTip = !allowed
          ? L(`禁用: [agents.${ctx.agent}].allowed_hosts`, `Disabled by [agents.${ctx.agent}].allowed_hosts`)
          : '';
        const tip = [`${hostDisplayName(hr.id)} (${hr.id})`, hostStatusLabel(st), lat.title || rttLabel, syncLabel, autoSuspHint, disallowedTip].filter(Boolean).join(' · ');
        const wantCls = `chip sp-host-chip${selected ? ' on' : ''}${!allowed ? ' is-disallowed' : ''}${st === 'offline' ? ' is-offline' : st === 'degraded' ? ' is-degraded' : ''}`;
        if (entry.b.className !== wantCls) entry.b.className = wantCls;
        entry.b.disabled = !allowed;
        if (entry.b.title !== tip) entry.b.title = tip;
        const wantDot = `dot dot-${st}`;
        if (entry.dot.className !== wantDot) entry.dot.className = wantDot;
        const disp = hostDisplayName(hr.id);
        if (entry.nameEl.textContent !== disp) entry.nameEl.textContent = disp;
        const badgeText = st === 'offline' ? L('离线', 'Offline') : (rttLabel || (st === 'degraded' ? L('降级', 'Degraded') : ''));
        entry.rttEl.classList.toggle('ws-hidden', !badgeText);
        if (badgeText && entry.rttEl.textContent !== badgeText) entry.rttEl.textContent = badgeText;
      }

      const warnKey = `${lang}|${ctx.targetHost}|${ctx.targetOffline ? 1 : 0}|${ctx.targetDegraded ? 1 : 0}|${ctx.targetHostRec?.error || ''}|${UI.busy.has(`probe-host:${ctx.targetHost}`) ? 1 : 0}`;
      if (sigs.hostWarn !== warnKey) {
        sigs.hostWarn = warnKey;
        const warnNodes = [];
        if (ctx.targetOffline) {
          warnNodes.push(h('div', { class: 'callout err sp-host-warn' },
            h('span', { class: 'grow' }, L(
              `主机「${hostDisplayName(ctx.targetHost)}」当前离线${ctx.targetHostRec?.error ? `（${ctx.targetHostRec.error}）` : ''}，请先重连后再新建会话。`,
              `Host "${hostDisplayName(ctx.targetHost)}" is offline${ctx.targetHostRec?.error ? ` (${ctx.targetHostRec.error})` : ''} — reconnect before creating a session.`,
            )),
            btn(L('重连', 'Retry'), {
              cls: 'xs',
              busyKey: `probe-host:${ctx.targetHost}`,
              onclick: async () => {
                const r = await probeHostApi(ctx.targetHost);
                if (r && r.status !== 'offline') loadTmuxSessions(ctx.targetHost);
              },
            })));
        } else if (ctx.targetDegraded) {
          warnNodes.push(h('div', { class: 'callout warn sp-host-warn' },
            h('span', { class: 'grow' }, L(
              `主机「${hostDisplayName(ctx.targetHost)}」连接降级${ctx.targetHostRec?.error ? `（${ctx.targetHostRec.error}）` : ''}，新建会话可能较慢。`,
              `Host "${hostDisplayName(ctx.targetHost)}" is degraded${ctx.targetHostRec?.error ? ` (${ctx.targetHostRec.error})` : ''} — spawning may take longer.`,
            )),
            btn(L('重连', 'Retry'), {
              cls: 'xs',
              busyKey: `probe-host:${ctx.targetHost}`,
              onclick: async () => {
                const r = await probeHostApi(ctx.targetHost);
                if (r && r.status !== 'offline') loadTmuxSessions(ctx.targetHost);
              },
            })));
        }
        hostWarnSlot.classList.toggle('ws-hidden', warnNodes.length === 0);
        hostWarnSlot.replaceChildren(...warnNodes);
      }
    }

    // 2. Agent chips — filtered to agents installed on `ctx.targetHost` when probed.
    const agents = ctx.availableAgents;
    const agentsIds = `${lang}|${ctx.targetHost}|${agents.map((a) => `${a}:${customAgentSpec(a)?.display_name || ''}:${customAgentSpec(a)?.bin || ''}`).join(',')}`;
    if (sigs.agentsIds !== agentsIds) {
      sigs.agentsIds = agentsIds;
      agentBtns = new Map();
      agentChipsWrap.replaceChildren(...agents.map((a) => {
        const cSpec = customAgentSpec(a);
        const b = h('button', {
          type: 'button',
          class: 'chip',
          title: cSpec ? `${cSpec.display_name || a} (${cSpec.bin || a})` : undefined,
          onclick: () => {
            const c = latestCtx;
            if (draft('sp:agent', c.agent) === a) return;
            const prevHost = c.targetHost;
            UI.drafts.set('sp:agent', a);
            if (UI.drafts.get('sp:hostManual') === '1' && !isHostAllowedForAgent(a, prevHost)) {
              UI.drafts.delete('sp:hostManual');
            }
            const nextHost = resolveSpawnTargetHost(a);
            UI.drafts.set('sp:host', nextHost);
            hydrateSpawnAgent(a, loadSpawnPrefs(), nextHost);
            const nextModel = UI.drafts.get(`sp:modelSel:${a}`);
            const nextEff = UI.drafts.get(`sp:effort:${a}`);
            const nextSpeed = a === 'codex' ? UI.drafts.get(`sp:speed:${a}`) : undefined;
            const nextPerm = a === 'dsh' ? UI.drafts.get(`sp:permMode:${a}`) : undefined;
            persistCurrent(a, nextModel, nextEff, nextSpeed, nextPerm);
            if (nextHost !== prevHost) {
              if (draft('sp:dir').trim()) UI.drafts.delete('sp:dir');
              UI.spawnMissingDir = null;
              UI.spawnErr = '';
              loadModels(nextHost);
              if (!S.tmuxSessionsByHost.has(nextHost)) loadTmuxSessions(nextHost);
            }
            if (a === 'codex') loadCodexDoctor(nextHost, { force: true });
            refreshSpawnModalInPlace();
          },
        }, cSpec?.display_name || a);
        agentBtns.set(a, b);
        return b;
      }));
    }
    for (const [a, b] of agentBtns.entries()) {
      b.classList.toggle('on', ctx.agent === a);
    }

    // 3. Model & Effort selects (skip overwriting if currently opened by user).
    const modelOpts = [...ctx.mInfo.models.map((m) => [m.id, m.label]), ['__custom__', L('自定义模型…', 'Custom model…')]];
    const effortOpts = ctx.isAgyOrch
      ? [['', L('固定配置（下方双模型）', 'Fixed (dual-model below)')]]
      : (ctx.fixedEffort ? [['', L('固定配置', 'Fixed')]] : ctx.effs.map((e) => [e, effortLabel(e)]));
    if (document.activeElement !== modelSel) syncSelectOptionsInPlace(modelSel, modelOpts, ctx.curSel);
    const modelsBusy = S.modelsLoading.has(ctx.targetHost);
    modelRefreshBtn.disabled = modelsBusy || ctx.targetOffline;
    modelRefreshBtn.textContent = modelsBusy ? '…' : L('↻ 刷新', '↻ Refresh');
    customModelInp.classList.toggle('ws-hidden', ctx.curSel !== '__custom__');
    effortSel.disabled = ctx.fixedEffort;
    if (document.activeElement !== effortSel) syncSelectOptionsInPlace(effortSel, effortOpts, ctx.fixedEffort ? '' : ctx.curEff);

    // 4. Agent-specific option panel (AGY Orchestrator dual-model OR Codex service tier OR DSH permission preset).
    const curCodexSandbox = ctx.agent === 'codex' ? (UI.drafts.get('sp:codexSandbox') || '') : '';
    const curCodexApproval = ctx.agent === 'codex' ? (UI.drafts.get('sp:codexApproval') || '') : '';
    const curCodexSearch = ctx.agent === 'codex' && UI.drafts.get('sp:codexSearch') === '1';
    const cxDoc = ctx.agent === 'codex' ? S.codexDoctorByHost.get(ctx.targetHost) : null;
    const cxDocFindings = Array.isArray(cxDoc?.findings) ? cxDoc.findings.map((f) => `${f.id}:${f.level}`).join(',') : '';
    const cxDocSig = ctx.agent === 'codex'
      ? `${ctx.targetHost}:${S.codexDoctorLoading.has(ctx.targetHost) ? 1 : 0}:${cxDoc ? `${cxDoc.ok ? 1 : 0}:${cxDoc.warnings || 0}:${cxDoc.errors || 0}:${cxDoc.fix_cmd || ''}:${cxDoc.error || ''}:${cxDocFindings}` : 'none'}`
      : '';
    const speedKeySig = (ctx.agent === 'agy' && ctx.isAgyOrch)
      ? `agy-orch|${lang}|${ctx.curSel}|${ctx.orchPlannerModel}|${ctx.orchPlannerEff}|${ctx.orchExecModel}|${ctx.orchExecEff}|${ctx.mInfo.models.length}`
      : ctx.agent === 'codex'
        ? `codex|${lang}|${ctx.curSel}|${ctx.curEff}|${ctx.curSpeed}|${ctx.speedTiers.join(',')}|${ctx.mInfo.models.length}|${curCodexSandbox}|${curCodexApproval}|${curCodexSearch ? 1 : 0}|${cxDocSig}`
        : ctx.agent === 'dsh'
          ? `dsh|${lang}|${ctx.curPerm}`
          : 'none';
    if (sigs.speed !== speedKeySig) {
      sigs.speed = speedKeySig;
      if (ctx.agent === 'agy' && ctx.isAgyOrch) {
        speedSlot.classList.remove('ws-hidden');
        speedSlot.replaceChildren(buildAgyOrchestratorPanel({
          mInfo: ctx.mInfo,
          plannerModel: ctx.orchPlannerModel,
          plannerEffort: ctx.orchPlannerEff,
          executorModel: ctx.orchExecModel,
          executorEffort: ctx.orchExecEff,
          onUpdate: (next) => {
            UI.drafts.set('sp:orchPlannerModel', next.plannerModel);
            UI.drafts.set('sp:orchPlannerEff', next.plannerEffort);
            UI.drafts.set('sp:orchExecModel', next.executorModel);
            UI.drafts.set('sp:orchExecEff', next.executorEffort);
            persistCurrent('agy', ctx.curSel, '', undefined, undefined, {
              planner_model: next.plannerModel,
              planner_effort: next.plannerEffort,
              executor_model: next.executorModel,
              executor_effort: next.executorEffort,
            });
            refreshSpawnModalInPlace();
          },
        }));
      } else if (ctx.agent === 'dsh') {
        speedSlot.classList.remove('ws-hidden');
        const activeMeta = DSH_PERMISSION_MODES.find((m) => m.id === ctx.curPerm) || DSH_PERMISSION_MODES[1];
        speedSlot.replaceChildren(h('div', { class: 'opt-panel', style: 'margin-top:2px' },
          h('div', { class: 'stack-xs' },
            h('label', { class: 'lbl', style: 'margin:0' }, L('权限限制（DeepSeek Harness）', 'Permission Preset (DeepSeek Harness)')),
            h('div', { class: 'chips', role: 'radiogroup', 'aria-label': L('权限限制', 'Permission Preset') },
              DSH_PERMISSION_MODES.map((m) => {
                const active = ctx.curPerm === m.id;
                const label = L(m.zh, m.en);
                return h('button', {
                  type: 'button',
                  class: `chip${active ? ' on' : ''}`,
                  role: 'radio',
                  'aria-checked': active ? 'true' : 'false',
                  'data-sp-dsh-perm': m.id,
                  title: L(m.descZh, m.descEn),
                  onclick: () => {
                    UI.drafts.set(ctx.permKey, m.id);
                    persistCurrent('dsh', ctx.curSel, ctx.curEff, undefined, m.id);
                    refreshSpawnModalInPlace();
                  },
                }, active ? `✓ ${label}` : label);
              }))),
          h('div', { class: 'muted', style: 'font-size:11.5px;line-height:1.45' },
            L(activeMeta.descZh, activeMeta.descEn))));
      } else if (ctx.agent !== 'codex') {
        speedSlot.classList.add('ws-hidden');
        speedSlot.replaceChildren();
      } else {
        speedSlot.classList.remove('ws-hidden');
        const speedOpts = [
          ['default', L('标准速度 (Default)', 'Standard (Default)')],
          ...(ctx.speedTiers.includes('fast') ? [['fast', L('Fast · 快速 (/fast · 2x)', 'Fast · Priority (/fast · 2x)')]] : []),
          ...(ctx.speedTiers.includes('ultrafast') ? [['ultrafast', L('Ultrafast · 极速 (/ultrafast)', 'Ultrafast (/ultrafast)')]] : []),
        ];
        const speedSelect = selectField(ctx.speedKey, speedOpts, ctx.curSpeed, { class: 'inp', style: 'width:100%' });
        speedSelect.addEventListener('change', () => {
          persistCurrent('codex', ctx.curSel, ctx.curEff, speedSelect.value);
          refreshSpawnModalInPlace();
        });
        const ultrafastModel = (ctx.mInfo.models || []).find((m) => Array.isArray(m.speed_tiers) && m.speed_tiers.includes('ultrafast'));
        const canPresetUltrafast = Boolean(ultrafastModel || ctx.speedTiers.includes('ultrafast'));
        const applyUltrafastPreset = () => {
          const targetModel = ctx.speedTiers.includes('ultrafast') ? ctx.curSel : (ultrafastModel?.id || ctx.curSel);
          const nextEffs = effortsForModel(ctx.mInfo, targetModel);
          let nextEff = ctx.curEff;
          if (!nextEffs.includes(nextEff)) nextEff = nextEffs.includes(ctx.mInfo.default_effort) ? ctx.mInfo.default_effort : (nextEffs[0] || '');
          UI.drafts.set(ctx.selKey, targetModel);
          UI.drafts.set(ctx.effKey, nextEff);
          UI.drafts.set(ctx.speedKey, 'ultrafast');
          persistCurrent('codex', targetModel, nextEff, 'ultrafast');
          refreshSpawnModalInPlace();
        };
        const applyUltraFastPreset = () => {
          const ultraModel = ctx.speedTiers.includes('fast') && effortsForModel(ctx.mInfo, ctx.curSel).includes('ultra')
            ? ctx.curSel
            : ((ctx.mInfo.models || []).find((m) => Array.isArray(m.efforts) && m.efforts.includes('ultra') && Array.isArray(m.speed_tiers) && m.speed_tiers.includes('fast'))?.id || ctx.curSel);
          const nextEffs = effortsForModel(ctx.mInfo, ultraModel);
          const nextEff = nextEffs.includes('ultra') ? 'ultra' : (nextEffs[nextEffs.length - 1] || '');
          const nextTiers = speedTiersForModel(ctx.mInfo, ultraModel);
          const nextTier = nextTiers.includes('fast') ? 'fast' : 'default';
          UI.drafts.set(ctx.selKey, ultraModel);
          UI.drafts.set(ctx.effKey, nextEff);
          UI.drafts.set(ctx.speedKey, nextTier);
          persistCurrent('codex', ultraModel, nextEff, nextTier);
          refreshSpawnModalInPlace();
        };
        const isUltrafastActive = ctx.curSpeed === 'ultrafast';
        const isUltraFastActive = ctx.curEff === 'ultra' && ctx.curSpeed === 'fast';
        const sandboxOpts = [
          ['', L('默认全权绕过 (bypass)', 'Default bypass (full)')],
          ['workspace-write', L('workspace-write · 工作区可写', 'workspace-write')],
          ['read-only', L('read-only · 仅只读', 'read-only')],
          ['danger-full-access', L('danger-full-access · 完全访问', 'danger-full-access')],
        ];
        const approvalOpts = [
          ['', L('跟随默认（完全访问免审批）', 'Default (bypass on full access)')],
          ['on-request', L('on-request · 按需审批', 'on-request')],
          ['never', L('never · 永不询问', 'never')],
        ];
        const sandboxSel = selectField('sp:codexSandbox', sandboxOpts, curCodexSandbox, { class: 'inp sm', style: 'width:100%' });
        sandboxSel.addEventListener('change', () => refreshSpawnModalInPlace());
        const approvalSel = selectField('sp:codexApproval', approvalOpts, curCodexApproval, { class: 'inp sm', style: 'width:100%' });
        approvalSel.addEventListener('change', () => refreshSpawnModalInPlace());
        const searchToggle = h('label', { class: 'codex-launch-check' },
          h('input', {
            type: 'checkbox',
            checked: curCodexSearch,
            onchange: (e) => {
              UI.drafts.set('sp:codexSearch', e.target.checked ? '1' : '0');
              refreshSpawnModalInPlace();
            },
          }),
          h('span', null, L('启用实时联网搜索 (--search)', 'Enable live web search (--search)')));
        speedSlot.replaceChildren(h('div', { class: 'opt-panel', style: 'margin-top:2px' },
          h('div', { class: 'opt-grid', style: 'align-items:end' },
            h('div', { class: 'stack-xs' },
              h('label', { class: 'lbl', style: 'margin:0' }, L('服务速度档位（Codex service_tier）', 'Speed Tier (Codex service_tier)')),
              speedSelect),
            h('div', { class: 'stack-xs' },
              h('label', { class: 'lbl', style: 'margin:0' }, L('快捷性能预设', 'Quick Presets')),
              h('div', { class: 'chips' },
                canPresetUltrafast ? h('button', {
                  type: 'button',
                  class: `chip${isUltrafastActive ? ' on' : ''}`,
                  'data-sp-preset': 'ultrafast',
                  title: L('最低延迟极速模式：等价于 /ultrafast（gpt-6.2-sol 支持）', 'Lowest-latency mode: equivalent to /ultrafast (gpt-6.2-sol)'),
                  onclick: applyUltrafastPreset,
                }, L('/ultrafast 极速', '/ultrafast')) : null,
                h('button', {
                  type: 'button',
                  class: `chip${isUltraFastActive ? ' on' : ''}`,
                  'data-sp-preset': 'ultra-fast',
                  title: L('Ultra 最高思考强度 + Fast 2x 加速（比 Ultrafast 慢但推理更深）', 'Ultra reasoning effort + Fast 2x tier (deeper reasoning than Ultrafast)'),
                  onclick: applyUltraFastPreset,
                }, 'Ultra + Fast')))),
          h('div', { class: 'opt-grid', style: 'margin-top:8px;align-items:end' },
            h('div', { class: 'stack-xs' },
              h('label', { class: 'lbl', style: 'margin:0' }, L('沙箱隔离 (-s / --sandbox)', 'Sandbox (-s / --sandbox)')),
              sandboxSel),
            h('div', { class: 'stack-xs' },
              h('label', { class: 'lbl', style: 'margin:0' }, L('审批策略 (-a / --ask-for-approval)', 'Approval (-a / --ask-for-approval)')),
              approvalSel)),
          h('div', { style: 'margin-top:6px' }, searchToggle),
          h('div', { class: 'muted', style: 'font-size:11.5px;line-height:1.45;margin-top:4px' },
            L('留空沙箱/审批时默认开启全权绕过；指定任一选项后将按严格沙箱策略启动。',
              'Defaults to full bypass when unset; selecting sandbox or approval launches with explicit Codex policy flags.')),
          h('div', { style: 'margin-top:8px' }, renderCodexDoctorStrip(ctx.targetHost))));
      }
    }

    // 5. Workspace & Sync slot (supports symmetrical workspace binding across local and all SSH hosts).
    const isSyncedWsMode = ctx.syncCapable && ctx.syncMode === 'sync';
    const curSyncDir = draft('sp:syncLocalDir').trim();
    const curWsGrp = draft('sp:wsGroup') || ctx.syncDefaultGroup || DEFAULT_TMUX_SESSION;
    const missingSig = UI.spawnMissingDir ? `${UI.spawnMissingDir.hostId}:${UI.spawnMissingDir.path}` : '';
    const wsKeySig = [
      lang,
      ctx.hasMultiHosts ? 1 : 0,
      ctx.targetHost,
      ctx.syncCapable ? 1 : 0,
      ctx.syncMode,
      ctx.syncHost,
      ctx.syncSources.map((h) => `${h.id}:${hostDisplayName(h.id)}`).join(','),
      S.sync?.available ? 1 : 0,
      S.sync?.version || '',
      UI.drafts.get('sp:createDir') === '1' ? 1 : 0,
      curSyncDir,
      curWsGrp,
      ctx.syncProjects.slice(0, 6).join(','),
      ctx.syncGroups.join(','),
      missingSig,
      UI.spawnErr || '',
      UI.busy.has('spawn-sess') ? 1 : 0,
      ctx.targetOffline ? 1 : 0,
    ].join('|');

    const sessPlaceholder = ctx.loadingSessions
      ? L('正在获取远端 tmux 会话…', 'Loading remote tmux sessions…')
      : L(`默认 ${DEFAULT_TMUX_SESSION}（自动创建）`, `Default: ${DEFAULT_TMUX_SESSION} (auto-created)`);

    if (sigs.ws !== wsKeySig) {
      sigs.ws = wsKeySig;
      const dirLabel = ctx.hasMultiHosts
        ? L(`工作目录（${hostDisplayName(ctx.targetHost)}，留空默认 ~/.agent_session）`, `Working directory (${hostDisplayName(ctx.targetHost)}; defaults to ~/.agent_session)`)
        : L('工作目录（留空默认 ~/.agent_session）', 'Working directory (defaults to ~/.agent_session)');
      const dirPlaceholder = ctx.hasMultiHosts
        ? L(`默认 ${hostDisplayName(ctx.targetHost)} 上的 ~/.agent_session`, `Defaults to ~/.agent_session on ${hostDisplayName(ctx.targetHost)}`)
        : L('留空默认 ~/.agent_session', 'Defaults to ~/.agent_session');
      const dirInp = field('sp:dir', { class: 'inp mono', list: dlId, placeholder: dirPlaceholder, autocomplete: 'off' }, '');
      dirInp.addEventListener('input', () => {
        if (UI.spawnMissingDir || UI.spawnErr) {
          UI.spawnMissingDir = null;
          UI.spawnErr = '';
          refreshSpawnModalInPlace();
        }
      });
      const autoCreateDir = UI.drafts.get('sp:createDir') === '1';
      const createDirChk = h('label', { class: 'sp-create-dir-opt' },
        h('input', {
          type: 'checkbox',
          checked: autoCreateDir,
          onchange: (e) => {
            if (e.target.checked) UI.drafts.set('sp:createDir', '1');
            else UI.drafts.delete('sp:createDir');
            UI.spawnMissingDir = null;
            UI.spawnErr = '';
            refreshSpawnModalInPlace();
          },
        }),
        L('目录不存在时自动创建', 'Auto-create directory if missing'));
      const missingDirBanner = UI.spawnMissingDir
        ? h('div', { class: 'callout warn sp-missing-dir' },
          h('div', { class: 'sp-missing-dir-body' },
            h('div', null, L(
              `工作目录尚不存在${UI.spawnMissingDir.hostId !== 'local' ? `（${hostDisplayName(UI.spawnMissingDir.hostId)}）` : ''}：`,
              `Working directory does not exist${UI.spawnMissingDir.hostId !== 'local' ? ` (on ${hostDisplayName(UI.spawnMissingDir.hostId)})` : ''}:`,
            )),
            h('code', null, UI.spawnMissingDir.path)),
          btn(L('创建目录并启动', 'Create & Launch'), {
            cls: 'sm primary',
            busyKey: 'spawn-sess',
            disabled: ctx.targetOffline,
            onclick: () => create(true),
          }))
        : null;
      const buildSessInputBlock = (lblText) => h('div', null,
        h('label', { class: 'lbl', title: L(`在 ${hostDisplayName(ctx.targetHost)} 上运行的 tmux 会话名`, `tmux session name on ${hostDisplayName(ctx.targetHost)}`) }, lblText),
        field('sp:session', { class: 'inp mono', list: sessDlId, placeholder: sessPlaceholder, autocomplete: 'off' }));

      if (ctx.syncCapable) {
        const mutagenReady = S.sync?.available === true;
        const activeWsHost = ctx.syncHost || ctx.syncSources[0]?.id || 'local';
        const activeWsName = hostDisplayName(activeWsHost);
        const switchSyncMode = (nextMode, nextSyncHost = '') => {
          const same = ctx.syncMode === nextMode && (nextMode !== 'sync' || ctx.syncHost === nextSyncHost);
          if (same) return;
          UI.drafts.set('sp:syncMode', nextMode);
          if (nextMode === 'sync') {
            UI.drafts.set('sp:syncHost', nextSyncHost);
            UI.drafts.delete('sp:dir');
            if (ctx.syncHost !== nextSyncHost) {
              UI.drafts.delete('sp:syncLocalDir');
              UI.drafts.delete('sp:wsGroupManual');
            }
            const nextWs = rankedHostWorkspaces(nextSyncHost);
            if (!draft('sp:syncLocalDir').trim() && nextWs.defaultProject) {
              UI.drafts.set('sp:syncLocalDir', nextWs.defaultProject);
              if (UI.drafts.get('sp:wsGroupManual') !== '1') {
                const matchedGrp = nextWs.projectGroupMap.get(nextWs.defaultProject) || nextWs.defaultGroup;
                if (matchedGrp) UI.drafts.set('sp:wsGroup', matchedGrp);
              }
            } else if (UI.drafts.get('sp:wsGroupManual') !== '1' && nextWs.defaultGroup) {
              UI.drafts.set('sp:wsGroup', nextWs.defaultGroup);
            }
          } else {
            UI.drafts.delete('sp:syncHost');
            UI.drafts.delete('sp:syncLocalDir');
          }
          UI.spawnMissingDir = null;
          UI.spawnErr = '';
          refreshSpawnModalInPlace();
        };
        const bindSourceProject = (dirPath) => {
          UI.drafts.set('sp:syncMode', 'sync');
          UI.drafts.set('sp:syncHost', activeWsHost);
          UI.drafts.set('sp:syncLocalDir', dirPath);
          if (!draft('sp:dir').trim()) UI.drafts.delete('sp:dir');
          if (UI.drafts.get('sp:wsGroupManual') !== '1') {
            const matchedGrp = ctx.syncProjectGroupMap.get(dirPath) || ctx.syncDefaultGroup || DEFAULT_TMUX_SESSION;
            UI.drafts.set('sp:wsGroup', matchedGrp);
          }
          UI.spawnMissingDir = null;
          UI.spawnErr = '';
          refreshSpawnModalInPlace();
        };
        const syncSourceInp = field('sp:syncLocalDir', {
          class: 'inp mono',
          list: localDlId,
          placeholder: L(`选择或输入 ${activeWsName} 工作区路径…`, `Pick or enter a workspace path on ${activeWsName}…`),
          autocomplete: 'off',
        });
        syncSourceInp.addEventListener('input', () => {
          const val = syncSourceInp.value.trim();
          const matchedGrp = val ? ctx.syncProjectGroupMap.get(val) : '';
          if (matchedGrp && UI.drafts.get('sp:wsGroupManual') !== '1' && UI.drafts.get('sp:wsGroup') !== matchedGrp) {
            UI.drafts.set('sp:wsGroup', matchedGrp);
            const gSel = workspaceSlot.querySelector('.sp-ws-group-sel');
            if (gSel) gSel.value = matchedGrp;
          }
          if (UI.spawnErr) {
            UI.spawnErr = '';
            refreshSpawnModalInPlace();
          }
        });
        const quickSourceChips = ctx.syncProjects.slice(0, 6);
        const wsGroupOpts = [
          ...ctx.syncGroups.map((g) => [g, g]),
          ['__custom__', L('＋ 新建分组…', '+ New group…')],
        ];
        const wsGrpSel = selectField('sp:wsGroup', wsGroupOpts, curWsGrp, { class: 'inp sp-ws-group-sel', style: 'width:100%' });
        wsGrpSel.addEventListener('change', () => {
          UI.drafts.set('sp:wsGroupManual', '1');
          refreshSpawnModalInPlace();
        });
        const customWsGrpInp = curWsGrp === '__custom__'
          ? field('sp:wsGroupCustom', { class: 'inp sm mono', style: 'margin-top:6px', placeholder: L('输入新的侧边栏分组名…', 'Enter new sidebar group name…'), autocomplete: 'off' })
          : null;

        workspaceSlot.replaceChildren(h('div', { class: 'sp-ws-panel stack-xs' },
          h('div', { class: 'sp-ws-head' },
            h('label', { class: 'lbl', style: 'margin:0' }, L('工作区位置', 'Workspace Location')),
            mutagenReady
              ? span('tag soft-synced', `Mutagen ${S.sync?.version || 'ready'}`)
              : span('tag soft-warn', L('需安装 Mutagen', 'Mutagen missing'))),
          h('div', { class: 'chips' },
            h('button', {
              type: 'button',
              class: `chip${!isSyncedWsMode ? ' on' : ''}`,
              'data-sp-wsmode': 'native',
              onclick: () => switchSyncMode('native'),
            }, L(`使用 ${hostDisplayName(ctx.targetHost)} 目录`, `Use ${hostDisplayName(ctx.targetHost)} dir`)),
            ...ctx.syncSources.map((sh) => {
              const shName = hostDisplayName(sh.id);
              const isThisSync = isSyncedWsMode && activeWsHost === sh.id;
              return h('button', {
                type: 'button',
                class: `chip${isThisSync ? ' on' : ''}`,
                'data-sp-wsmode': `sync:${sh.id}`,
                title: L(
                  `将「${shName}」工程与「${hostDisplayName(ctx.targetHost)}」镜像目录实时双向同步，Agent 原生读写且侧边栏按「${shName}」归组`,
                  `Bidirectionally sync a ${shName} project with ${hostDisplayName(ctx.targetHost)}; Agent edits natively and groups under ${shName}`,
                ),
                onclick: () => switchSyncMode('sync', sh.id),
              }, L(`绑定 ${shName} 工作区（双向同步）`, `Sync ${shName} Workspace`));
            })),
          isSyncedWsMode
            ? h('div', { class: 'stack-xs', style: 'margin-top:4px' },
              !mutagenReady ? h('div', { class: 'callout warn', style: 'padding:8px 10px;font-size:12px' },
                L('未检测到本地 mutagen 命令。请在本机执行 ', 'Mutagen CLI not found on Hub. Run '),
                h('code', null, 'brew install mutagen-io/mutagen/mutagen'),
                L(' 后即可自动双向同步。', ' to enable automatic bidirectional sync.')) : null,
              h('div', null,
                h('label', { class: 'lbl' }, L(`${activeWsName} 工作区目录（${activeWsName}）`, `${activeWsName} Workspace Directory (${activeWsName})`)),
                syncSourceInp,
                quickSourceChips.length ? h('div', { class: 'chips sp-ws-quick', style: 'margin-top:6px' }, quickSourceChips.map((p) => {
                  const isPicked = curSyncDir === p;
                  const gHint = ctx.syncProjectGroupMap.get(p);
                  return h('button', {
                    type: 'button',
                    class: `chip sm${isPicked ? ' on' : ''}`,
                    title: gHint ? `${p} (${gHint})` : p,
                    onclick: () => bindSourceProject(p),
                  }, baseFolderName(p) || p);
                })) : null),
              h('div', { class: 'opt-grid', style: 'margin-top:4px;align-items:start' },
                h('div', null,
                  h('label', { class: 'lbl', title: L(`将此会话归组在「${activeWsName}」侧边栏的哪个分组下`, `Group this session under which group on ${activeWsName}`) }, L(`归属分组（${activeWsName}）`, `Group (${activeWsName})`)),
                  wsGrpSel,
                  customWsGrpInp),
                buildSessInputBlock(L('算力端 tmux 会话（选填）', 'Compute tmux Session (opt)'))),
              h('div', { class: 'sp-ws-note muted' },
                L(
                  `默认自动与 ${hostDisplayName(ctx.targetHost)} 的 ~/.starfane/synced/<项目>-<哈希> 实时双向同步，启动前先行同步首轮文件；会话卡片将归组在「${activeWsName}」并标注 ⚡ ${hostDisplayName(ctx.targetHost)}。`,
                  `Auto-syncs with ~/.starfane/synced/<project>-<hash> on ${hostDisplayName(ctx.targetHost)} with initial pre-sync before launch, and groups under ${activeWsName} with a ⚡ ${hostDisplayName(ctx.targetHost)} badge.`,
                )),
              h('details', { class: 'sp-ws-adv' },
                h('summary', null, L(`高级：指定 ${hostDisplayName(ctx.targetHost)} 镜像路径（通常留空自动生成）`, `Advanced: custom ${hostDisplayName(ctx.targetHost)} mirror path (leave blank to auto-derive)`)),
                h('div', { style: 'margin-top:6px' }, dirInp)))
            : h('div', null,
              h('label', { class: 'lbl' }, dirLabel),
              dirInp,
              createDirChk,
              missingDirBanner)));
      } else {
        workspaceSlot.replaceChildren(h('div', null,
          h('label', { class: 'lbl' }, dirLabel),
          dirInp,
          createDirChk,
          missingDirBanner));
      }

      // 6. Tmux Window & (when native mode) Session input row.
      const tmuxNameBlock = h('div', null,
        h('label', { class: 'lbl' }, L('tmux 窗口名（Window，选填）', 'tmux Window (optional)')),
        field('sp:name', { class: 'inp mono', placeholder: L(`留空顺延命名（如 ${ctx.agent}-1）`, `Auto-numbered if blank (e.g. ${ctx.agent}-1)`), autocomplete: 'off' }));
      if (isSyncedWsMode) {
        tmuxSlot.replaceChildren(tmuxNameBlock);
      } else {
        tmuxSlot.replaceChildren(h('div', { class: 'opt-grid', style: 'align-items:start' },
          buildSessInputBlock(L('tmux 会话（Session，选填）', 'tmux Session (optional)')),
          tmuxNameBlock));
      }
    } else {
      // Even without rebuilding workspaceSlot, sync placeholders if loadingSessions/agent changed.
      const sessInp = root.querySelector('[data-draft="sp:session"]');
      if (sessInp && sessInp.placeholder !== sessPlaceholder) sessInp.placeholder = sessPlaceholder;
      const nameInp = tmuxSlot.querySelector('[data-draft="sp:name"]');
      if (nameInp) nameInp.placeholder = L(`留空顺延命名（如 ${ctx.agent}-1）`, `Auto-numbered if blank (e.g. ${ctx.agent}-1)`);
    }

    // 7. Spawn vs Codex Historical Threads tab mode + Submit button state in place.
    const isHistoryTab = UI.spawnTab === 'codex_history';
    const tabSig = `${lang}|${isHistoryTab ? 'hist' : 'new'}`;
    if (sigs.tabs !== tabSig) {
      sigs.tabs = tabSig;
      headTabs.replaceChildren(
        h('button', {
          type: 'button',
          role: 'tab',
          class: !isHistoryTab ? 'on' : '',
          'aria-selected': !isHistoryTab ? 'true' : 'false',
          onclick: () => {
            UI.spawnTab = 'new';
            refreshSpawnModalInPlace();
          },
        }, L('新建会话', 'New Session')),
        h('button', {
          type: 'button',
          role: 'tab',
          class: isHistoryTab ? 'on' : '',
          'aria-selected': isHistoryTab ? 'true' : 'false',
          onclick: () => {
            UI.spawnTab = 'codex_history';
            if (!S.codexThreadsByHost.has(ctx.targetHost) && S.codexThreadsState.get(ctx.targetHost) !== 'loading') {
              loadCodexThreads(ctx.targetHost, { q: UI.codexHistoryQuery, includeArchived: UI.codexHistoryArchived });
            }
            refreshSpawnModalInPlace();
          },
        }, L('Codex 历史线程', 'Codex History')),
      );
    }

    agentBlock.classList.toggle('ws-hidden', isHistoryTab);
    modelEffortGrid.classList.toggle('ws-hidden', isHistoryTab);
    const errTextVal = (!isHistoryTab && UI.spawnErr) ? UI.spawnErr : '';
    if (sigs.spawnErr !== errTextVal) {
      sigs.spawnErr = errTextVal;
      if (errTextVal) {
        spawnErrSlot.classList.remove('ws-hidden');
        spawnErrSlot.replaceChildren(
          h('div', { class: 'callout err', style: 'padding:9px 12px;font-size:12.5px' },
            h('span', { style: 'word-break:break-word' }, errTextVal)),
        );
      } else {
        spawnErrSlot.classList.add('ws-hidden');
        spawnErrSlot.replaceChildren();
      }
    }
    if (isHistoryTab) speedSlot.classList.add('ws-hidden');
    else if (ctx.agent === 'codex' || ctx.agent === 'dsh' || (ctx.agent === 'agy' && ctx.isAgyOrch)) speedSlot.classList.remove('ws-hidden');
    workspaceSlot.classList.toggle('ws-hidden', isHistoryTab);
    tmuxSlot.classList.toggle('ws-hidden', isHistoryTab);
    promptBlock.classList.toggle('ws-hidden', isHistoryTab);
    codexHistorySlot.classList.toggle('ws-hidden', !isHistoryTab);
    submitBtnEl.classList.toggle('ws-hidden', isHistoryTab);

    if (isHistoryTab) {
      const hState = S.codexThreadsState.get(ctx.targetHost) || 'idle';
      const hErr = S.codexThreadsErr.get(ctx.targetHost) || '';
      const threads = S.codexThreadsByHost.get(ctx.targetHost) || [];
      if (hState === 'idle' && !ctx.targetOffline) {
        queueMicrotask(() => loadCodexThreads(ctx.targetHost, { q: UI.codexHistoryQuery, includeArchived: UI.codexHistoryArchived }));
      }
      const busyResume = [...UI.busy].filter((k) => k.startsWith('resume-cx:')).sort().join(',');
      const histSig = `${lang}|${ctx.targetHost}|${ctx.targetOffline ? 1 : 0}|${hState}|${hErr}|${UI.codexHistoryArchived ? 1 : 0}|${threads.map((t) => `${t.id}:${t.live_session_id || ''}:${t.live_state || ''}`).join(',')}|${busyResume}`;
      if (sigs.codexHist !== histSig) {
        sigs.codexHist = histSig;
        const qInp = h('input', {
          type: 'search',
          class: 'inp sm grow',
          placeholder: L('按标题、目录、分支或线程 ID 筛选…', 'Search title, cwd, branch, or thread ID…'),
          value: UI.codexHistoryQuery || '',
          onkeydown: (e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              UI.codexHistoryQuery = qInp.value;
              loadCodexThreads(ctx.targetHost, { q: UI.codexHistoryQuery, includeArchived: UI.codexHistoryArchived });
            }
          },
          oninput: (e) => { UI.codexHistoryQuery = e.target.value; },
        });
        const archChk = h('label', { class: 'codex-launch-check', style: 'white-space:nowrap' },
          h('input', {
            type: 'checkbox',
            checked: Boolean(UI.codexHistoryArchived),
            onchange: (e) => {
              UI.codexHistoryArchived = e.target.checked;
              loadCodexThreads(ctx.targetHost, { q: UI.codexHistoryQuery, includeArchived: UI.codexHistoryArchived });
            },
          }),
          h('span', null, L('含已归档', 'Archived')));
        const bar = h('div', { class: 'codex-hist-bar' },
          qInp,
          archChk,
          btn(L('搜索', 'Search'), {
            cls: 'sm',
            disabled: hState === 'loading' || ctx.targetOffline,
            onclick: () => {
              UI.codexHistoryQuery = qInp.value;
              loadCodexThreads(ctx.targetHost, { q: UI.codexHistoryQuery, includeArchived: UI.codexHistoryArchived });
            },
          }));
        let bodyNode;
        if (ctx.targetOffline) {
          bodyNode = emptyState(L('主机离线', 'Host Offline'), L('请先重连该主机后再读取 Codex 历史线程。', 'Reconnect this host to browse Codex threads.'));
        } else if (hState === 'loading' && !threads.length) {
          bodyNode = skeleton(4);
        } else if (hState === 'err') {
          bodyNode = errorBanner(
            L(`读取 Codex 历史线程失败：${hErr}`, `Failed to load Codex threads: ${hErr}`),
            L('重试', 'Retry'),
            () => loadCodexThreads(ctx.targetHost, { q: UI.codexHistoryQuery, includeArchived: UI.codexHistoryArchived }),
          );
        } else if (!threads.length) {
          bodyNode = emptyState(
            L('未找到 Codex 历史线程', 'No Codex Threads Found'),
            L('该主机的 ~/.codex/state_5.sqlite 中暂无匹配的根会话记录。', 'No matching root threads in ~/.codex/state_5.sqlite on this host.'),
          );
        } else {
          bodyNode = h('div', { class: 'codex-hist-list' }, threads.map((t) => {
            const isLive = Boolean(t.live_session_id && t.live_state !== 'suspended');
            const isSusp = Boolean(t.live_session_id && t.live_state === 'suspended');
            const actionBtn = isLive
              ? btn(L('已在线 · 打开', 'Open Live'), {
                cls: 'sm ghost',
                onclick: () => { closeModal(); APP.openSession(t.live_session_id); },
              })
              : btn(isSusp ? L('唤醒线程', 'Wake') : L('恢复线程', 'Resume'), {
                cls: 'sm primary',
                busyKey: `resume-cx:${t.id}`,
                onclick: () => resumeCodexThreadApi({
                  thread_id: t.id,
                  host_id: ctx.targetHost,
                  cwd: t.cwd || undefined,
                }),
              });
            return h('div', { class: 'codex-hist-item' },
              h('div', { class: 'codex-hist-main' },
                h('div', { class: 'codex-hist-title' }, t.title || t.id),
                h('div', { class: 'codex-hist-meta' },
                  t.model ? span('tag mono', t.model) : null,
                  t.reasoning_effort ? span('tag mono', t.reasoning_effort) : null,
                  t.git_branch ? span('tag soft-slate mono', t.git_branch) : null,
                  t.archived ? span('tag soft-amber', L('已归档', 'Archived')) : null,
                  t.updated_at_ms ? span('muted tabular', ago(t.updated_at_ms)) : null),
                t.cwd ? h('div', { class: 'codex-hist-cwd mono trunc', title: t.cwd }, t.cwd) : null),
              h('div', { class: 'codex-hist-act' }, actionBtn));
          }));
        }
        codexHistorySlot.replaceChildren(bar, bodyNode);
      }
    }

    const isBusy = UI.busy.has('spawn-sess');
    submitBtnEl.textContent = isBusy
      ? (isSyncedWsMode ? L('同步并创建…', 'Syncing & Creating…') : L('创建中…', 'Creating…'))
      : (isSyncedWsMode ? L('同步并新建会话', 'Sync & Create Session') : L('新建交互会话', 'Create Session'));
    submitBtnEl.classList.toggle('is-busy', isBusy);
    submitBtnEl.disabled = Boolean(isBusy || ctx.targetOffline);
    submitBtnEl.title = ctx.targetOffline ? L('请先重连离线主机后再新建会话', 'Reconnect the offline host before creating a session') : '';
  };

  return { root, patch };
}

function cleanupScopedSessions() {
  const scope = UI.cleanupScope;
  const allActive = rootSessions().filter((s) => s.state !== 'ended');
  if (!scope || !scope.hostId) return allActive;
  return allActive.filter((s) => hostOf(s) === scope.hostId && (scope.group == null || tmuxGroupOf(s) === scope.group));
}

function cleanupPartition(list) {
  const autoIdle = [];
  const allIdle = [];
  const suspended = [];
  let workingCount = 0;
  let autoCount = 0;
  for (const s of list) {
    const isAuto = isAutoSpawnedSession(s);
    if (isAuto) autoCount++;
    if (s.state === 'idle' && canSuspendSession(s)) {
      allIdle.push(s);
      if (isAuto) autoIdle.push(s);
    } else if (s.state === 'suspended' && canCloseSessionWindow(s) && !s.rollover_to && Boolean(String(s.pane || '').trim())) {
      suspended.push(s);
    } else if (['working', 'starting', 'needs_permission', 'needs_input', 'error'].includes(s.state)) {
      workingCount++;
    }
  }
  return { autoIdle, allIdle, suspended, workingCount, autoCount };
}

function computeCleanupModalSig() {
  const lang = getLang();
  const scope = UI.cleanupScope;
  const scopeKey = scope?.hostId ? `${scope.hostId}:${scope.group ?? '*'}` : 'all';
  const allActive = rootSessions().filter((s) => s.state !== 'ended');
  const sessSig = allActive
    .map((s) => `${s.session_id}:${s.state}:${hostOf(s)}:${tmuxGroupOf(s)}:${isAutoSpawnedSession(s) ? 1 : 0}:${canSuspendSession(s) ? 1 : 0}:${canCloseSessionWindow(s) ? 1 : 0}:${s.rollover_to ? 1 : 0}:${s.pane ? 1 : 0}`)
    .sort()
    .join(',');
  return [
    'cleanup',
    lang,
    scopeKey,
    UI.cleanupConfirmClose ? 1 : 0,
    UI.cleanupPolicyIdleMins ?? '',
    UI.cleanupPolicyArchiveHours ?? '',
    UI.cleanupPolicyCap ?? '',
    discoveryPolicySig(S.discoveryPolicy),
    UI.busy.has('batch:suspend_idle') ? 1 : 0,
    UI.busy.has('batch:close_suspended') ? 1 : 0,
    UI.busy.has('discovery:policy') ? 1 : 0,
    sessSig,
  ].join('|');
}

function cleanupPolicyChipValues(presets, current) {
  return presets.includes(current) ? presets : [...presets, current].sort((a, b) => a - b);
}

function cleanupModalBody() {
  const pol = normalizeDiscoveryPolicy(S.discoveryPolicy);
  const selIdle = UI.cleanupPolicyIdleMins != null ? UI.cleanupPolicyIdleMins : pol.auto_spawned_idle_suspend_mins;
  const selArchHours = UI.cleanupPolicyArchiveHours != null ? UI.cleanupPolicyArchiveHours : pol.auto_spawned_suspended_archive_hours;
  const selCap = UI.cleanupPolicyCap != null ? UI.cleanupPolicyCap : pol.auto_spawned_max_awake_idle_per_host;
  const scope = UI.cleanupScope;
  const scoped = cleanupScopedSessions();
  const { autoIdle, allIdle, suspended, workingCount, autoCount } = cleanupPartition(scoped);
  const userIdleCount = Math.max(0, allIdle.length - autoIdle.length);
  const suspendBusy = UI.busy.has('batch:suspend_idle');
  const closeBusy = UI.busy.has('batch:close_suspended');
  const policyBusy = UI.busy.has('discovery:policy');
  const anyBusy = suspendBusy || closeBusy || policyBusy;

  const hosts = sortedHosts();
  const scopePills = [];
  scopePills.push(h('button', {
    type: 'button',
    class: `chip${!scope ? ' on' : ''}`,
    disabled: anyBusy,
    onclick: () => { UI.cleanupScope = null; UI.cleanupConfirmClose = false; APP.schedule(); },
  }, L('全部主机', 'All Hosts')));
  for (const hRec of hosts) {
    if (!hRec?.id) continue;
    const isHostActive = Boolean(scope && scope.hostId === hRec.id && scope.group == null);
    scopePills.push(h('button', {
      type: 'button',
      class: `chip${isHostActive ? ' on' : ''}`,
      disabled: anyBusy,
      onclick: () => { UI.cleanupScope = { hostId: hRec.id, group: null }; UI.cleanupConfirmClose = false; APP.schedule(); },
    }, hostDisplayName(hRec.id)));
  }
  if (scope?.hostId && scope.group != null) {
    scopePills.push(h('button', {
      type: 'button',
      class: 'chip on',
      disabled: anyBusy,
      onclick: () => {},
    }, `${hostDisplayName(scope.hostId)} · ${groupDisplayName(scope.group)}`));
  }

  const statGrid = h('div', { class: 'cleanup-stats' },
    h('div', { class: 'cleanup-stat' },
      span('cleanup-stat-lbl', L('自动开启空闲', 'Auto-spawned idle')),
      span('cleanup-stat-val tabular', String(autoIdle.length)),
      span('cleanup-stat-sub', L(`自动标记 ${autoCount} 个`, `${autoCount} auto-tagged`))),
    h('div', { class: 'cleanup-stat' },
      span('cleanup-stat-lbl', L('全部可休眠空闲', 'Resumable idle')),
      span('cleanup-stat-val tabular', String(allIdle.length)),
      span('cleanup-stat-sub', userIdleCount > 0 ? L(`含 ${userIdleCount} 个手动会话`, `incl. ${userIdleCount} manual`) : L('均可安全休眠', 'All safe to suspend'))),
    h('div', { class: 'cleanup-stat' },
      span('cleanup-stat-lbl', L('已休眠占位', 'Suspended')),
      span('cleanup-stat-val tabular', String(suspended.length)),
      span('cleanup-stat-sub', L('支持原位唤醒', 'Resumable later'))),
    h('div', { class: 'cleanup-stat' },
      span('cleanup-stat-lbl', L('工作中 / 受保护', 'Active / protected')),
      span('cleanup-stat-val tabular', String(workingCount)),
      span('cleanup-stat-sub', L('批量操作绝不触及', 'Never touched'))));

  const quickActions = h('div', { class: 'cleanup-section' },
    h('div', { class: 'cleanup-sec-head' },
      h('span', { class: 'cleanup-sec-title' }, L('一键整理当前范围', 'Quick Cleanup')),
      span('muted', L(`${scoped.length} 个未结束会话`, `${scoped.length} active root session(s)`))),
    h('div', { class: 'cleanup-act-row' },
      btn(
        suspendBusy
          ? L('正在休眠…', 'Suspending…')
          : L(`休眠自动空闲 (${autoIdle.length})`, `Suspend Auto Idle (${autoIdle.length})`),
        {
          cls: 'primary sm',
          disabled: !autoIdle.length || anyBusy,
          title: L('仅休眠 Agent/流水线自动开启且支持续聊的空闲会话，不触碰手动会话', 'Suspend only agent/pipeline auto-spawned idle sessions'),
          onclick: () => batchSessionsApi('suspend_idle', autoIdle.map((s) => s.session_id)),
        },
      ),
      btn(
        L(`休眠全部空闲 (${allIdle.length})`, `Suspend All Idle (${allIdle.length})`),
        {
          cls: 'sm',
          disabled: !allIdle.length || anyBusy,
          title: L('休眠当前范围内所有可原位唤醒的空闲会话', 'Suspend all resumable idle sessions in current scope'),
          onclick: () => batchSessionsApi('suspend_idle', allIdle.map((s) => s.session_id)),
        },
      ),
      !UI.cleanupConfirmClose
        ? btn(
          closeBusy
            ? L('正在清理…', 'Closing…')
            : L(`清理已休眠占位 (${suspended.length})`, `Close Suspended (${suspended.length})`),
          {
            cls: 'danger sm',
            disabled: !suspended.length || anyBusy,
            title: L('批量关闭当前范围内已休眠会话对应的 tmux 窗口（进入二次确认）', 'Close suspended tmux windows in scope (confirmation step)'),
            onclick: () => { UI.cleanupConfirmClose = true; APP.schedule(); },
          },
        )
        : null),
    UI.cleanupConfirmClose && suspended.length > 0
      ? h('div', { class: 'cleanup-confirm-box stack-xs' },
        h('div', { class: 'cleanup-confirm-title' },
          L(`确认关闭 ${suspended.length} 个已休眠会话的 tmux 窗口？`, `Close ${suspended.length} suspended session window(s)?`)),
        h('p', { class: 'cleanup-confirm-desc' },
          L('仅关闭已休眠占位窗口以释放侧栏与终端标签；工作中与空闲会话不会被关闭。', 'Only closes suspended placeholder windows; working and idle sessions stay intact.')),
        h('ul', { class: 'cleanup-preview-list' },
          ...suspended.slice(0, 8).map((s) => h('li', null,
            span('cleanup-preview-host', hostDisplayName(hostOf(s))),
            span('cleanup-preview-name trunc', `${sessionLabel(s)}${isAutoSpawnedSession(s) ? ` [${L('自动', 'Auto')}]` : ''}`),
            span('mono muted', s.tmux_target || s.pane || ''))),
          suspended.length > 8
            ? h('li', { class: 'muted' }, L(`…以及其余 ${suspended.length - 8} 个已休眠会话`, `…and ${suspended.length - 8} more suspended session(s)`))
            : null),
        h('div', { class: 'row-nowrap', style: 'justify-content:flex-end;gap:8px' },
          btn(L('取消', 'Cancel'), {
            cls: 'ghost sm',
            disabled: closeBusy,
            onclick: () => { UI.cleanupConfirmClose = false; APP.schedule(); },
          }),
          btn(
            closeBusy
              ? L('正在关闭…', 'Closing…')
              : L(`确认关闭 ${suspended.length} 个窗口`, `Confirm Close (${suspended.length})`),
            {
              cls: 'danger sm',
              disabled: closeBusy,
              onclick: () => batchSessionsApi('close_suspended', suspended.map((s) => s.session_id)),
            },
          )))
      : null);

  const idleOpts = cleanupPolicyChipValues([0, 10, 20, 30, 60], selIdle);
  const archOpts = cleanupPolicyChipValues([0, 6, 12, 24, 48], selArchHours);
  const capOpts = cleanupPolicyChipValues([0, 4, 6, 8, 12], selCap);
  const policyDirty = selIdle !== pol.auto_spawned_idle_suspend_mins
    || selArchHours !== pol.auto_spawned_suspended_archive_hours
    || selCap !== pol.auto_spawned_max_awake_idle_per_host;

  const policySection = h('div', { class: 'cleanup-section' },
    h('div', { class: 'cleanup-sec-head' },
      h('span', { class: 'cleanup-sec-title' }, L('自动开启会话防爆策略', 'Auto-Spawned Protection Policy')),
      span('tag', policyDirty ? L('未保存', 'Unsaved') : L('当前生效', 'Active'))),
    h('p', { class: 'cleanup-policy-note' },
      L('仅作用于 Agent / 流水线自动开启的会话（卡片标记「自动」或位于 starfane-sessions）；休眠超时后自动归档隐藏（可在「含已结束」中回看历史），用户手动会话永不受影响。',
        'Applies ONLY to agent/pipeline auto-spawned sessions (marked "Auto"). Suspended ones past TTL archive automatically (history preserved under Show ended). Manual sessions are never affected.')),
    h('div', { class: 'cleanup-policy-row' },
      span('cleanup-policy-lbl', L('闲置自动休眠阈值', 'Idle auto-suspend')),
      h('div', { class: 'chips' }, ...idleOpts.map((mins) => h('button', {
        type: 'button',
        class: `chip${selIdle === mins ? ' on' : ''}`,
        disabled: anyBusy,
        onclick: () => { UI.cleanupPolicyIdleMins = mins; APP.schedule(); },
      }, mins === 0 ? L('关闭', 'Off') : L(`${mins} 分钟`, `${mins}m`))))),
    h('div', { class: 'cleanup-policy-row' },
      span('cleanup-policy-lbl', L('休眠自动归档阈值', 'Auto-archive suspended')),
      h('div', { class: 'chips' }, ...archOpts.map((hrs) => h('button', {
        type: 'button',
        class: `chip${selArchHours === hrs ? ' on' : ''}`,
        disabled: anyBusy,
        onclick: () => { UI.cleanupPolicyArchiveHours = hrs; APP.schedule(); },
      }, hrs === 0 ? L('关闭', 'Off') : L(`${hrs} 小时`, `${hrs}h`))))),
    h('div', { class: 'cleanup-policy-row' },
      span('cleanup-policy-lbl', L('单机清醒空闲上限（LRU 休眠）', 'Max awake idle / host (LRU)')),
      h('div', { class: 'chips' }, ...capOpts.map((cap) => h('button', {
        type: 'button',
        class: `chip${selCap === cap ? ' on' : ''}`,
        disabled: anyBusy,
        onclick: () => { UI.cleanupPolicyCap = cap; APP.schedule(); },
      }, cap === 0 ? L('不限', 'Unlimited') : L(`${cap} 个`, `${cap}`))))),
    h('div', { class: 'row', style: 'justify-content:space-between;gap:8px;margin-top:4px' },
      span('muted', pol.global_auto_suspend_idle_mins > 0
        ? L(`注：全局兜底闲置休眠当前为 ${pol.global_auto_suspend_idle_mins} 分钟`, `Global idle suspend fallback: ${pol.global_auto_suspend_idle_mins}m`)
        : L('手动会话全局兜底：已关闭（永久保护）', 'Global fallback for manual sessions: Off (protected)')),
      btn(
        policyBusy
          ? L('保存并巡检中…', 'Applying…')
          : (policyDirty ? L('保存并立即执行', 'Save & Apply Now') : L('立即执行策略巡检', 'Run Policy Sweep Now')),
        {
          cls: policyDirty ? 'primary sm' : 'sm',
          disabled: anyBusy,
          onclick: () => updateDiscoveryPolicyApi({
            auto_spawned_idle_suspend_mins: selIdle,
            auto_spawned_suspended_archive_hours: selArchHours,
            auto_spawned_max_awake_idle_per_host: selCap,
          }),
        },
      )));

  return h('div', { class: 'modal-shell cleanup-modal' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('整理与防爆控制', 'Session Cleanup & Safeguards')),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      h('div', { class: 'chips cleanup-scope-chips' }, ...scopePills),
      statGrid,
      quickActions,
      policySection),
    h('div', { class: 'modal-foot' },
      btn(L('完成', 'Done'), { cls: 'sm', onclick: closeModal })));
}

function computeRewindModalSig() {
  const lang = getLang();
  const sid = UI.rewindSessionId || '';
  const s = sid ? S.sessions.get(sid) : null;
  const st = sid ? S.checkpoints.get(sid) : null;
  const items = st?.data?.checkpoints || [];
  const itemSig = items
    .map((c) => `${c.id}:${c.turn_index ?? ''}:${c.has_code_snapshot ? 1 : 0}:${c.snapshot_valid ? 1 : 0}:${c.diff_from_current?.files_changed ?? ''}`)
    .join(',');
  return [
    'rewind',
    lang,
    sid,
    s?.state || '',
    s?.pane || '',
    UI.rewindTurnIndex ?? '',
    UI.rewindCheckpointId || '',
    UI.rewindNotifyAgent ? 1 : 0,
    UI.rewindErr || '',
    UI.busy.has(`rewind:${sid}`) ? 1 : 0,
    UI.busy.has(`key:${sid}`) ? 1 : 0,
    st?.state || 'idle',
    st?.err || '',
    st?.data?.is_git_repo ? 1 : 0,
    itemSig,
  ].join('|');
}

function rewindDiffLabel(ck) {
  if (!ck.has_code_snapshot) return L('仅对话节点', 'Conversation turn');
  if (!ck.snapshot_valid) return L('代码快照已过期', 'Snapshot expired');
  const d = ck.diff_from_current;
  if (!d) return L('有代码快照', 'Code snapshot');
  if (!d.files_changed) return L('与当前代码一致', 'Matches current code');
  return L(
    `较当前变动 ${d.files_changed} 文件 (+${d.insertions} / -${d.deletions})`,
    `${d.files_changed} file(s) changed since (+${d.insertions} / -${d.deletions})`,
  );
}

function rewindModalBody() {
  const sid = UI.rewindSessionId || '';
  const s = sid ? S.sessions.get(sid) : null;
  const entry = sid ? S.checkpoints.get(sid) : null;
  const data = entry?.data || null;
  const loading = entry?.state === 'loading' && !data;
  const busy = UI.busy.has(`rewind:${sid}`);
  const items = Array.isArray(data?.checkpoints) ? data.checkpoints : [];
  const agent = String(s?.agent || '').toLowerCase();
  const supportsInplace = Boolean(data?.supports_inplace_rewind)
    || agent === 'claude'
    || agent === 'agy'
    || agent === 'codex';
  const inplaceKind = data?.inplace_strategy || (agent === 'codex' ? 'codex_revert' : (supportsInplace ? 'native_tui' : ''));
  const isWorking = s?.state === 'working';
  const isEnded = s?.state === 'ended';
  const isSuspended = s?.state === 'suspended';
  const keyBusy = UI.busy.has(`key:${sid}`);
  const canSendEsc = Boolean(isWorking && s?.pane && !s.is_subagent && !isEnded && !isSuspended);
  const renderWorkingEscBanner = (msg) => h('div', { class: `rewind-tier-warn${canSendEsc ? ' has-action' : ''}` },
    span('rewind-tier-warn-msg', msg),
    canSendEsc
      ? btn(keyBusy ? L('发送 Esc 中…', 'Sending Esc…') : L('发送 Esc 中断', 'Send Esc'), {
        cls: 'xs rewind-esc-btn',
        disabled: busy || keyBusy,
        title: L('向当前终端发送 Esc 中断生成；会话停止后下方回溯按钮将自动解锁', 'Send Esc to the terminal pane to interrupt generation; rewind actions unlock automatically once idle'),
        onclick: () => sendSessionKeyApi(sid, 'Escape'),
      })
      : null);

  let sel = items.find((c) => UI.rewindCheckpointId && c.id === UI.rewindCheckpointId)
    || items.find((c) => UI.rewindTurnIndex != null && c.turn_index === UI.rewindTurnIndex)
    || items[0]
    || null;
  const selId = sel?.id || '';

  const headActs = [];
  headActs.push(btn(L('刷新', 'Refresh'), {
    cls: 'xs ghost',
    disabled: busy || entry?.state === 'loading',
    onclick: () => loadCheckpoints(sid),
  }));
  headActs.push(btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal }));

  const metaTags = [];
  if (s) {
    metaTags.push(agentTag(s.custom_agent ? { ...s, agent: 'custom' } : s.agent));
    metaTags.push(span('tag host-pfx', hostDisplayName(hostOf(s), s)));
  }
  if (data?.is_git_repo && data?.repo_root) {
    metaTags.push(span('tag soft-green', `Git · ${base(data.repo_root)}`));
  } else if (data && !data.is_git_repo) {
    metaTags.push(span('tag soft-amber', L('非 Git 目录', 'Non-Git dir')));
  }

  let content = null;
  if (!s) {
    content = emptyState(L('会话不存在', 'Session Not Found'), L('该会话可能已关闭或被清理。', 'Session may have been closed.'));
  } else if (loading) {
    content = skeleton(5);
  } else if (entry?.state === 'err' && !data) {
    content = errorBanner(L(`读取检查点失败：${entry.err}`, `Failed to load checkpoints: ${entry.err}`), L('重试', 'Retry'), () => loadCheckpoints(sid));
  } else if (!items.length) {
    const canQuickNativeTui = inplaceKind === 'native_tui' && s.pane && !isEnded && !isSuspended && !isWorking;
    const emptyBody = emptyState(
      L('暂无可回溯的轮次记录', 'No Rewind Points Yet'),
      L('发送消息后会自动记录各轮检查点与 Git 代码快照；如果会话已经在终端内有多轮对话，也可以直接唤起原生 /rewind。',
        'Prompts sent through Starfane automatically capture Git tree snapshots and turn checkpoints.'),
      canQuickNativeTui ? btn(L('唤起原生 /rewind 菜单', 'Open Native /rewind'), {
        cls: 'sm primary',
        disabled: busy,
        onclick: () => rewindSessionApi(sid, { strategy: 'inplace', mode: 'conversation' }),
      }) : null,
    );
    content = isWorking && canSendEsc
      ? h('div', { class: 'stack-sm' },
        renderWorkingEscBanner(L('当前会话仍在生成中，请先按 Esc 中断停止后再唤起原生 /rewind。', 'Session is actively working; interrupt with Esc before opening native /rewind.')),
        emptyBody)
      : emptyBody;
  } else {
    const listEl = h('div', { class: 'rewind-list', role: 'listbox', 'aria-label': L('历史检查点', 'Checkpoints') },
      ...items.map((ck) => {
        const isSel = ck.id === selId;
        const isBackup = ck.kind === 'pre_rewind';
        const hasDiff = Boolean(ck.diff_from_current?.files_changed);
        return h('button', {
          type: 'button',
          class: `rewind-item${isSel ? ' is-selected' : ''}${isBackup ? ' is-backup' : ''}`,
          disabled: busy,
          onclick: () => {
            UI.rewindCheckpointId = ck.id;
            UI.rewindTurnIndex = ck.turn_index ?? null;
            UI.rewindErr = '';
            APP.schedule();
          },
        },
        h('div', { class: 'rewind-item-top' },
          h('span', { class: 'row-nowrap', style: 'gap:6px;min-width:0' },
            isBackup
              ? span('tag soft-plum', L('回溯前备份', 'Pre-rewind Backup'))
              : span('outline-item-idx', `#${ck.turn_index ?? '?'}`),
            ck.created_ms ? span('muted tabular', clock(ck.created_ms)) : null),
          span(
            `tag ${!ck.has_code_snapshot ? '' : (!ck.snapshot_valid ? 'soft-red' : (hasDiff ? 'soft-amber' : 'soft-green'))}`,
            rewindDiffLabel(ck),
          )),
        h('div', { class: 'rewind-item-prompt' }, ck.prompt_preview || L('（空消息）', '(empty prompt)')));
      }));

    const filesPreview = sel?.diff_from_current?.files?.length
      ? h('div', { class: 'rewind-files' },
        ...sel.diff_from_current.files.map((fp) => span('tag mono', fp)))
      : null;

    const isBackup = sel?.kind === 'pre_rewind';
    const hasCodeSnap = Boolean(sel?.has_code_snapshot && sel?.snapshot_valid);
    const canCode = Boolean(hasCodeSnap && !isWorking);
    const canConv = Boolean(sel && !isBackup);
    const canInplace = Boolean(
      supportsInplace
      && canConv
      && !isEnded
      && !isWorking
      && !(inplaceKind === 'native_tui' && isSuspended),
    );
    const canInplaceBoth = Boolean(canInplace && canCode);
    const inplaceBlockedMsg = isEnded
      ? L('当前会话已结束，无法原地回溯；可使用下方「新建延续分支」。', 'Session ended; use Branch below instead.')
      : isWorking
        ? L('当前会话仍在生成中，请先按 Esc 中断停止后再执行回溯。', 'Session is actively working; interrupt with Esc before rewinding.')
        : (inplaceKind === 'native_tui' && isSuspended)
          ? L('会话当前已休眠：请先唤醒后再执行原地 /rewind，或直接使用下方「新建延续分支」。', 'Session is suspended; wake it first for native /rewind or use Branch below.')
          : '';

    const actionBox = sel
      ? h('div', { class: 'rewind-act-box' },
        h('div', { class: 'rewind-act-head' },
          span('cleanup-sec-title', isBackup
            ? L('已选中：回溯前安全备份', 'Selected: Pre-rewind Backup')
            : L(`已选中：第 #${sel.turn_index ?? '?'} 轮之前`, `Selected: Before Turn #${sel.turn_index ?? '?'}`)),
          sel.tree_sha ? span('tag mono', sel.tree_sha.slice(0, 8)) : null),
        sel.prompt_text
          ? h('div', { class: 'rewind-sel-full' }, sel.prompt_text)
          : null,
        filesPreview,
        inplaceBlockedMsg
          ? (isWorking
            ? renderWorkingEscBanner(inplaceBlockedMsg)
            : h('div', { class: 'rewind-tier-warn' }, inplaceBlockedMsg))
          : null,
        supportsInplace
          ? h('div', { class: 'rewind-tier is-primary' },
            h('div', { class: 'rewind-tier-head' },
              span('cleanup-sec-title', L('原地回溯（不新开窗口）', 'In-place Rewind (same window)')),
              span('tag soft-green', L('推荐', 'Recommended'))),
            h('div', { class: 'rewind-tier-sub' },
              inplaceKind === 'codex_revert'
                ? L('使用 Codex thread/revert 裁掉第 #k 轮及之后历史，按需恢复 Git 代码后在原窗恢复会话，并自动把原 Prompt 填回输入框。',
                  'Uses Codex thread/revert to roll back history in-place, restores Git if selected, resumes in the same pane, and refills the prompt.')
                : L('自动在原会话中回退至第 #k 轮之前（按需先恢复 Git 代码），清空终端草稿并将原提问填回下方输入框，留在阅读模式直接修改重发。',
                  'Automatically rewinds the conversation to before turn #k in-place (restoring Git if selected), clears the terminal prompt, and refills the original prompt into the composer in Reading Mode.')),
            !isBackup
              ? h('div', { class: 'cleanup-act-row' },
                btn(
                  busy ? L('执行中…', 'Rewinding…') : L('同时回滚代码与对话（原地）', 'Restore Code & Chat (In-place)'),
                  {
                    cls: canInplaceBoth ? 'primary sm' : 'sm',
                    disabled: busy || !canInplaceBoth,
                    title: !hasCodeSnap
                      ? L('该轮未采集到 Git 代码快照', 'No Git snapshot recorded for this turn')
                      : L('先恢复代码快照，再在原会话中回退对话（保留前序完整记忆）', 'Restore code snapshot and rewind conversation in-place'),
                    onclick: () => rewindSessionApi(sid, {
                      strategy: 'inplace',
                      mode: 'both',
                      checkpoint_id: sel.id,
                      turn_index: sel.turn_index,
                    }),
                  },
                ),
                btn(L('仅回退对话（原地）', 'Rewind Chat Only (In-place)'), {
                  cls: !canInplaceBoth && canInplace ? 'primary sm' : 'sm',
                  disabled: busy || !canInplace,
                  title: L('保留当前工作区文件，仅原地回溯对话至该轮之前', 'Keep files and rewind conversation in-place'),
                  onclick: () => rewindSessionApi(sid, {
                    strategy: 'inplace',
                    mode: 'conversation',
                    checkpoint_id: sel.id,
                    turn_index: sel.turn_index,
                  }),
                }),
                btn(
                  L('仅回滚代码', 'Restore Code Only'),
                  {
                    cls: 'sm',
                    disabled: busy || !canCode,
                    title: L('仅恢复工作区文件（自动保留备份），不裁减对话', 'Restore workspace files only'),
                    onclick: () => rewindSessionApi(sid, {
                      mode: 'code',
                      checkpoint_id: sel.id,
                      turn_index: sel.turn_index,
                      notify_agent: UI.rewindNotifyAgent,
                    }),
                  },
                ))
              : h('div', { class: 'cleanup-act-row' },
                btn(busy ? L('恢复中…', 'Restoring…') : L('恢复到此备份代码', 'Restore Backup Code'), {
                  cls: 'primary sm',
                  disabled: busy || !canCode,
                  onclick: () => rewindSessionApi(sid, {
                    mode: 'code',
                    checkpoint_id: sel.id,
                    turn_index: sel.turn_index,
                    notify_agent: UI.rewindNotifyAgent,
                  }),
                })))
          : h('div', { class: 'rewind-tier is-primary' },
            h('div', { class: 'rewind-tier-head' },
              span('cleanup-sec-title', L('工作区代码回滚', 'Workspace Code Rollback'))),
            h('div', { class: 'cleanup-act-row' },
              btn(
                busy ? L('执行中…', 'Restoring…') : (isBackup ? L('恢复到此备份代码', 'Restore Backup Code') : L('仅回滚代码', 'Restore Code Only')),
                {
                  cls: 'primary sm',
                  disabled: busy || !canCode,
                  onclick: () => rewindSessionApi(sid, {
                    mode: 'code',
                    checkpoint_id: sel.id,
                    turn_index: sel.turn_index,
                    notify_agent: UI.rewindNotifyAgent,
                  }),
                },
              ))),
        hasCodeSnap && !isBackup
          ? h('label', { class: 'rewind-notify-opt' },
            h('input', {
              type: 'checkbox',
              checked: UI.rewindNotifyAgent,
              onchange: (e) => { UI.rewindNotifyAgent = Boolean(e.target.checked); },
            }),
            span(null, L('仅回滚代码时，自动提示当前 Agent 重新读取修改过的文件', 'Notify awake agent after code-only restore')))
          : null,
        !isBackup
          ? h('div', { class: 'rewind-tier is-secondary' },
            h('div', { class: 'rewind-tier-head' },
              span('cleanup-sec-title', L('新建延续分支（保留原会话）', 'Branch New Session (keep original)'))),
            h('div', { class: 'rewind-tier-sub' },
              L('不改动原会话：新开一个干净分支并自动注入第 #1..#(k-1) 轮前序上下文（原空闲会话会休眠保留）。',
                'Keeps original session untouched, spawns a new branch, and injects prior turns once ready.')),
            h('div', { class: 'cleanup-act-row' },
              btn(L('分支对话并回滚代码', 'Branch + Restore Code'), {
                cls: supportsInplace ? 'ghost sm' : 'primary sm',
                disabled: busy || !canCode || !canConv,
                onclick: () => rewindSessionApi(sid, {
                  mode: 'both',
                  strategy: 'handoff',
                  checkpoint_id: sel.id,
                  turn_index: sel.turn_index,
                }),
              }),
              btn(L('仅分支对话', 'Branch Chat Only'), {
                cls: 'ghost sm',
                disabled: busy || !canConv,
                onclick: () => rewindSessionApi(sid, {
                  mode: 'conversation',
                  strategy: 'handoff',
                  checkpoint_id: sel.id,
                  turn_index: sel.turn_index,
                }),
              })))
          : null)
      : null;

    content = h('div', { class: 'stack-sm' },
      data && !data.is_git_repo
        ? h('div', { class: 'cleanup-policy-note' },
          L('提示：当前会话工作区未检测到 Git 仓库，Starfane 将以「仅回退对话」方式回溯（代码文件保持原样）。',
            'Note: workspace is not a Git repository; conversation rewind works normally while code restore is disabled.'))
        : null,
      listEl,
      actionBox);
  }

  return h('div', { class: 'modal-shell rewind-modal' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('div', { class: 'stack-xs', style: 'gap:4px' },
        h('h3', null, L('时空回溯 · /rewind', 'Rewind · /rewind')),
        metaTags.length ? h('div', { class: 'row', style: 'gap:5px;flex-wrap:wrap' }, ...metaTags) : null),
      h('div', { class: 'row-nowrap', style: 'gap:6px' }, ...headActs)),
    h('div', { class: 'modal-body stack' },
      UI.rewindErr ? errorBanner(UI.rewindErr) : null,
      content),
    h('div', { class: 'modal-foot', style: 'justify-content:space-between' },
      span('muted', L('回滚代码前会自动保存当前工作区快照；原地回溯不新开会话窗口。',
        'Code restores auto-save a pre-rewind backup; in-place rewind stays in the same session.')),
      btn(L('取消', 'Close'), { cls: 'sm', disabled: busy, onclick: closeModal })));
}

function pipelineModalBody(pb) {
  const isDebug = pb === 'debug';
  const scope = `modal:${pb}`;
  const goalKey = `${scope}:goal`;
  const bindKey = `${scope}:bind`;
  const projKey = `${scope}:proj`;
  const curDir = currentSession()?.git_root || currentSession()?.cwd || knownProjects()[0] || '';
  const pv = UI.parsePreviews[scope];
  const bindInp = field(bindKey, { class: 'inp', placeholder: isDebug ? L('选填：如 快速排查用 agy，深挖根因用 codex', 'Optional: e.g. triage with agy, deep RCA with codex') : L('选填：如 计划用 claude，实现用 codex，Review 用 agy', 'Optional: e.g. plan with claude, implement with codex, review with agy') });
  bindInp.addEventListener('input', () => queueParse(scope, pb, projKey, bindKey, curDir));
  const submit = () => act(`mcreate:${pb}`, async () => {
    const goal = draft(goalKey).trim();
    const utt = draft(bindKey).trim();
    const proj = draft(projKey, curDir).trim();
    const combined = [goal, utt].filter(Boolean).join(L('；', '; '));
    if (!combined) throw new Error(isDebug ? L('请描述故障现象', 'Please describe the symptom') : L('请描述需求目标', 'Please describe the feature goal'));
    const parsed = pv?.data && pv.text === utt ? pv.data : null;
    let p = isDebug
      ? await api('POST', '/api/debug', { project_root: proj, symptom: goal || combined, utterance: utt || combined, auto_confirm: UI.autoConfirm })
      : await api('POST', '/api/pipelines', { req: { playbook: 'feature', project_root: proj, goal: goal || combined, bindings: parsed?.bindings || {}, source: { via: 'web', utterance: combined } }, auto_confirm: UI.autoConfirm });
    p = upsertPipeline(p.pipeline || p);
    if (UI.autoConfirm && p.status === 'awaiting_binding_confirm') p = upsertPipeline(await api('POST', `/api/pipelines/${enc(p.id)}/confirm`, {}));
    UI.drafts.delete(goalKey);
    UI.drafts.delete(bindKey);
    delete UI.parsePreviews[scope];
    UI.modal = null;
    APP.go('pipelines', p.id);
    return p;
  }, (p) => L(`${p.id} 已创建`, `${p.id} created`));
  return h('div', { class: 'modal-shell' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' }, h('h3', null, isDebug ? L('发起两速查错', 'New Two-Speed Debug') : L('发起新功能协作', 'New Feature Pipeline')), btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      h('div', null, h('label', { class: 'lbl' }, isDebug ? L('故障现象 / 报错描述', 'Symptom / Error description') : L('需求目标', 'Feature Goal')),
        attachModalAutoGrow(field(goalKey, { tag: 'textarea', rows: 3, class: 'inp modal-autogrow-ta', placeholder: isDebug ? L('例如：POST /login 偶发 500', 'e.g. POST /login intermittently returns 500') : L('例如：给设置页增加导出 CSV 能力', 'e.g. Add CSV export to Settings page') }))),
      h('div', null, h('label', { class: 'lbl' }, L('模型绑定话术（选填，留空用默认配置）', 'Model routing instructions (optional, uses defaults if empty)')), bindInp),
      pv?.data ? h('div', { class: 'row' }, span('muted', L('解析预览：', 'Parsed bindings: ')), ...PLAYBOOK_STAGES[pb].map((k) => span('tag', `${stageName(k)}: ${shorthand(pv.data.resolved?.[k])}`))) : null,
      h('div', null, h('label', { class: 'lbl' }, L('项目目录（选填）', 'Project directory (optional)')), field(projKey, { class: 'inp mono', placeholder: L('留空自动使用当前会话目录', 'Defaults to current session cwd') }, curDir)),
      h('label', { class: 'row muted', style: 'font-size:13px;cursor:pointer' },
        h('input', { type: 'checkbox', checked: UI.autoConfirm, onchange: (e) => { UI.autoConfirm = e.target.checked; APP.schedule(); } }),
        L('自动确认绑定并立即启动首阶段', 'Auto-confirm bindings and start first stage immediately'))),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeModal }),
      btn(isDebug ? L('启动两速查错', 'Launch Debug') : L('启动新功能协作', 'Launch Pipeline'), { cls: 'primary', busyKey: `mcreate:${pb}`, onclick: submit })));
}

const MIGRATE_STAGES = [
  { id: 'preflight', zh: '迁移前预检', en: 'Preflight validation' },
  { id: 'suspend_source', zh: '休眠源会话（保留现场）', en: 'Suspend source session' },
  { id: 'sync_code', zh: '同步项目代码', en: 'Sync workspace code' },
  { id: 'transfer_state', zh: '转换并传输会话状态', en: 'Rewrite & transfer state' },
  { id: 'launch_target', zh: '在目标主机启动会话', en: 'Launch target session' },
  { id: 'verify_target', zh: '校验目标会话存活', en: 'Verify target session' },
];

function resolveMigrateChoices(pf) {
  const canNative = Boolean(pf?.can_native);
  const canRsync = Boolean(pf?.can_rsync);
  let mode = UI.drafts.get('sp/mig:mode');
  if (mode !== 'native' && mode !== 'handoff') {
    mode = pf?.default_mode || (canNative ? 'native' : 'handoff');
  }
  if (mode === 'native' && pf && !canNative) {
    mode = 'handoff';
  }
  let codeSync = UI.drafts.get('sp/mig:codeSync');
  if (codeSync !== 'rsync' && codeSync !== 'none') {
    codeSync = pf?.default_code_sync || (canRsync ? 'rsync' : 'none');
  }
  if (codeSync === 'rsync' && pf && !canRsync) {
    codeSync = 'none';
  }
  const suspendSource = mode === 'native' ? true : UI.drafts.get('sp/mig:suspend') !== '0';
  return { mode, codeSync, suspendSource, canNative, canRsync };
}

function computeMigrateModalSig() {
  const lang = getLang();
  const sid = UI.migrateSessionId || '';
  const s = sid ? S.sessions.get(sid) : null;
  const pf = UI.migratePreflight;
  const selHost = draft('sp/mig:host');
  const { mode, codeSync, suspendSource } = resolveMigrateChoices(pf);
  const job = UI.migrateJobId ? S.migrations.get(UI.migrateJobId) : null;
  const hostsSig = sortedHosts().map((x) => `${x.id}:${x.status}:${x.display_name || ''}`).join(',');
  const pfSig = pf
    ? `${pf.target_host}:${pf.suggested_target_dir || ''}:${pf.target_dir || ''}:${pf.can_native ? 1 : 0}:${pf.native_block_reason || ''}:${pf.can_rsync ? 1 : 0}:${pf.rsync_block_reason || ''}:${pf.agent_allowed_on_target ? 1 : 0}:${pf.target_dir_exists ? 1 : 0}:${pf.target_dir_has_files ? 1 : 0}:${pf.estimated_code_bytes ?? ''}:${(pf.warnings || []).join(';')}`
    : '';
  const jobSig = job
    ? `${job.job_id}:${job.status}:${job.current_stage}:${job.target_session_id || ''}:${job.target_pane_id || ''}:${job.error || ''}:${(job.warnings || []).join(';')}:${(job.steps || []).map((st) => `${st.stage}:${st.status}:${st.message}`).join(';')}`
    : '';
  return [
    'migrate',
    lang,
    sid,
    s?.state || '',
    s?.agent || '',
    selHost,
    mode,
    codeSync,
    suspendSource ? 1 : 0,
    UI.migratePreflightLoading ? 1 : 0,
    pfSig,
    UI.migrateErr || '',
    jobSig,
    UI.busy.has('migrate:start') ? 1 : 0,
    agentPoliciesDiffSig(S.agentPolicies),
    hostsSig,
  ].join('|');
}

function migrateModalBody() {
  const sid = UI.migrateSessionId || '';
  const s = sid ? S.sessions.get(sid) : null;
  const pf = UI.migratePreflight;
  const job = UI.migrateJobId ? S.migrations.get(UI.migrateJobId) : null;

  if (!s) {
    return h('div', { class: 'modal-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      h('div', { class: 'modal-head' },
        h('h3', null, L('转移会话到其他主机', 'Migrate Session to Host')),
        btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
      h('div', { class: 'modal-body' },
        h('div', { class: 'callout err' }, L('未找到该源会话或会话已关闭。', 'Source session not found or already closed.'))),
      h('div', { class: 'modal-foot' }, btn(L('关闭', 'Close'), { cls: 'ghost', onclick: closeModal })));
  }

  const srcHost = hostOf(s);
  const candidates = sortedHosts().filter((x) => x && x.id !== srcHost);
  let selHost = draft('sp/mig:host');
  if (!candidates.some((x) => x.id === selHost)) {
    selHost = candidates[0]?.id || '';
    if (selHost) UI.drafts.set('sp/mig:host', selHost);
  }
  const selHostRec = candidates.find((x) => x.id === selHost) || hostRecord(selHost);
  const targetHostOffline = selHostRec?.status === 'offline';
  const targetHostAllowed = Boolean(selHost) && isHostAllowedForAgent(s.agent, selHost) && (!pf || pf.target_host !== selHost || pf.agent_allowed_on_target);
  const { mode, codeSync, suspendSource, canNative, canRsync } = resolveMigrateChoices(pf);

  const head = h('div', { class: 'modal-head' },
    h('div', { class: 'row', style: 'gap:8px;min-width:0;flex-wrap:wrap' },
      h('h3', null, L('转移会话到其他主机', 'Migrate Session to Host')),
      agentTag(s.agent)),
    btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal }));

  const summaryCard = h('div', { class: 'migrate-meta' },
    h('div', { class: 'row', style: 'justify-content:space-between;flex-wrap:wrap;gap:6px' },
      h('strong', { style: 'font-size:13.5px' }, sessionLabel(s)),
      h('span', { class: 'tag mono' },
        `${hostDisplayName(srcHost, s)} → ${job ? hostDisplayName(job.target_host) : (selHost ? hostDisplayName(selHost) : '-')}`)),
    (s.cwd || s.git_root)
      ? h('div', { class: 'muted mono', style: 'font-size:12px;word-break:break-all' }, s.cwd || s.git_root)
      : null);

  if (job) {
    const stepByStage = new Map();
    for (const st of (job.steps || [])) {
      if (st?.stage) stepByStage.set(st.stage, st);
    }
    const isFinishedJob = job.status === 'done' || job.status === 'failed';
    const stepper = h('div', { class: 'migrate-steps' },
      ...MIGRATE_STAGES.map((meta) => {
        const step = stepByStage.get(meta.id);
        const stStatus = step?.status || 'pending';
        const icon = stStatus === 'done'
          ? '✓'
          : stStatus === 'running'
            ? '⏳'
            : stStatus === 'skipped'
              ? '−'
              : stStatus === 'failed'
                ? '✕'
                : '·';
        const badgeText = stStatus === 'done'
          ? L('完成', 'Done')
          : stStatus === 'running'
            ? L('进行中', 'Running')
            : stStatus === 'skipped'
              ? L('跳过', 'Skipped')
              : stStatus === 'failed'
                ? L('失败', 'Failed')
                : (isFinishedJob ? L('未执行', 'Not run') : L('等待', 'Pending'));
        return h('div', { class: `migrate-step is-${stStatus}` },
          h('span', { class: 'migrate-step-ico', 'aria-hidden': 'true' }, icon),
          h('div', { class: 'migrate-step-body' },
            h('div', { class: 'migrate-step-top' },
              h('span', { class: 'migrate-step-title' }, L(meta.zh, meta.en)),
              h('span', { class: `tag migrate-step-tag is-${stStatus}` }, badgeText)),
            step?.message ? h('div', { class: 'migrate-step-msg' }, step.message) : null));
      }));

    const warnBox = Array.isArray(job.warnings) && job.warnings.length > 0
      ? h('div', { class: 'callout warn stack-xs' }, ...job.warnings.map((w) => h('div', null, `⚠ ${w}`)))
      : null;

    const errBox = (job.status === 'failed' && (job.error || UI.migrateErr))
      ? h('div', { class: 'callout err' }, job.error || UI.migrateErr)
      : null;

    const okBox = job.status === 'done'
      ? h('div', { class: 'callout ok stack-xs' },
        h('strong', null, L('迁移已完成，新会话已在目标主机就绪', 'Migration complete — target session is live')),
        h('div', { class: 'mono', style: 'font-size:12px;word-break:break-all' },
          `${L('目标目录', 'Target dir')}: ${job.target_dir}`),
        (job.target_tmux_target || job.target_pane_id)
          ? h('div', { class: 'mono', style: 'font-size:12px' },
            `${L('目标窗格', 'Target pane')}: ${job.target_tmux_target || ''} ${job.target_pane_id ? `(${job.target_pane_id})` : ''}`.trim())
          : null)
      : null;

    const footBtns = [];
    if (job.status === 'failed') {
      footBtns.push(btn(L('返回修改', 'Back to Settings'), {
        cls: 'ghost',
        onclick: () => {
          clearMigratePollTimer();
          UI.migrateJobId = null;
          UI.migrateErr = '';
          APP.schedule();
        },
      }));
    }
    footBtns.push(btn(L('关闭', 'Close'), { cls: 'ghost', onclick: closeModal }));
    if (job.status === 'done' && job.target_session_id) {
      footBtns.push(btn(L('打开目标会话', 'Open Target Session'), {
        cls: 'primary',
        onclick: () => {
          const tid = job.target_session_id;
          closeModal();
          closeDrawer();
          loadAll().catch((e) => console.debug('post-migrate loadAll skipped:', e));
          APP.openSession(tid);
          APP.go('workspace', tid);
        },
      }));
    }

    return h('div', { class: 'modal-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      head,
      h('div', { class: 'modal-body stack' }, summaryCard, stepper, warnBox, errBox, okBox),
      h('div', { class: 'modal-foot' }, ...footBtns));
  }

  // Configuration / Preflight stage before starting job.
  const hostChips = candidates.map((hRec) => {
    const allowed = isHostAllowedForAgent(s.agent, hRec.id);
    const offline = hRec.status === 'offline';
    const degraded = hRec.status === 'degraded';
    const active = selHost === hRec.id;
    const dotCls = hRec.status === 'online' ? 'live' : (degraded ? 'connecting' : 'down');
    const title = !allowed
      ? L(`禁用: [agents.${s.agent}].allowed_hosts`, `Disabled by [agents.${s.agent}].allowed_hosts`)
      : `${hostDisplayName(hRec.id)} (${hostStatusLabel(hRec.status)})`;
    return h('button', {
      type: 'button',
      disabled: !allowed,
      title,
      class: `chip sp-host-chip${active ? ' on' : ''}${offline ? ' is-offline' : ''}${!allowed ? ' is-disallowed' : ''}`,
      onclick: () => {
        if (!allowed || selHost === hRec.id) return;
        UI.drafts.set('sp/mig:host', hRec.id);
        UI.drafts.delete('sp/mig:mode');
        UI.drafts.delete('sp/mig:codeSync');
        UI.migratePreflight = null;
        runMigratePreflight(s.session_id, hRec.id, { forceDirOverwrite: true });
      },
    },
    h('span', { class: `dot ${dotCls}`, style: 'width:6px;height:6px' }),
    h('span', null, hostDisplayName(hRec.id)),
    h('span', { class: 'sp-host-rtt' },
      !allowed
        ? L('禁用', 'Blocked')
        : (() => {
            const lat = hostLatencyInfo(hRec.id, hRec);
            return offline || degraded
              ? hostStatusLabel(hRec.status)
              : (lat.show ? fmtRtt(lat.rttMs) : hostStatusLabel(hRec.status));
          })()));
  });

  const dirHintParts = [];
  if (UI.migratePreflightLoading) {
    dirHintParts.push(L('正在检测目标主机目录、续聊状态与代码体积…', 'Probing target directory, resume state, and workspace size…'));
  } else if (pf && pf.target_host === selHost) {
    dirHintParts.push(
      pf.target_dir_exists
        ? (pf.target_dir_has_files ? L('目标目录已存在（包含文件，rsync 将保留未冲突文件）', 'Target dir exists with files') : L('目标目录已存在（空目录）', 'Target dir exists (empty)'))
        : L('目标目录不存在（迁移时将自动创建）', 'Target dir will be created'),
    );
    if (isFin(pf.estimated_code_bytes)) {
      dirHintParts.push(L(`预估代码体积: ${fmtBytes(pf.estimated_code_bytes)}`, `Est. code: ${fmtBytes(pf.estimated_code_bytes)}`));
    }
  }

  const startDisabled = Boolean(
    UI.migratePreflightLoading
    || !selHost
    || !targetHostAllowed
    || targetHostOffline
    || UI.busy.has('migrate:start'),
  );

  const onStart = () => act('migrate:start', async () => {
    UI.migrateErr = '';
    const targetDir = draft('sp/mig:targetDir').trim();
    const tmuxSess = draft('sp/mig:tmuxSession').trim();
    const winName = draft('sp/mig:windowName').trim();
    const extraExcludes = draft('sp/mig:excludes')
      .split(',')
      .map((x) => x.trim())
      .filter(Boolean);
    const body = {
      target_host: selHost,
      ...(targetDir ? { target_dir: targetDir } : {}),
      mode,
      code_sync: codeSync,
      suspend_source: suspendSource,
      ...(tmuxSess ? { tmux_session: tmuxSess } : {}),
      ...(winName ? { window_name: winName } : {}),
      ...(extraExcludes.length ? { extra_excludes: extraExcludes } : {}),
    };
    const created = await startMigrateSessionApi(s.session_id, body);
    if (created && created.job_id) {
      UI.migrateJobId = created.job_id;
      syncMigratePollTimer(created);
    }
    return created;
  }).catch((e) => {
    UI.migrateErr = errText(e);
    APP.schedule();
  });

  const dirInput = field('sp/mig:targetDir', {
    class: 'inp mono',
    placeholder: pf?.suggested_target_dir || s.cwd || '/path/on/target',
  });

  return h('div', { class: 'modal-shell' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    head,
    h('div', { class: 'modal-body stack' },
      summaryCard,
      h('div', null,
        h('label', { class: 'lbl' }, L('目标主机', 'Target Host')),
        candidates.length > 0
          ? h('div', { class: 'chip-row' }, ...hostChips)
          : h('div', { class: 'callout warn' }, L('当前没有其他可用主机。', 'No other configured hosts available.'))),
      targetHostOffline
        ? h('div', { class: 'callout err' }, L(`目标主机「${hostDisplayName(selHost)}」当前处于离线状态，请先确保节点在线后再转移。`, `Target host "${hostDisplayName(selHost)}" is currently offline.`))
        : null,
      !targetHostAllowed
        ? h('div', { class: 'callout err' }, L(`策略禁止将 ${s.agent} 迁移到「${hostDisplayName(selHost)}」。`, `Policy blocks ${s.agent} on "${hostDisplayName(selHost)}".`))
        : null,
      h('div', null,
        h('div', { class: 'row', style: 'justify-content:space-between;align-items:baseline' },
          h('label', { class: 'lbl' }, L('目标工作目录', 'Target Directory')),
          btn(L('重新检测', 'Re-check'), {
            cls: 'ghost sm',
            disabled: UI.migratePreflightLoading || !selHost,
            onclick: () => runMigratePreflight(s.session_id, selHost, { forceDirOverwrite: false }),
          })),
        dirInput,
        dirHintParts.length > 0
          ? h('div', { class: 'muted', style: 'font-size:12px;margin-top:5px' }, dirHintParts.join(' · '))
          : null),
      h('div', null,
        h('label', { class: 'lbl' }, L('迁移模式', 'Migration Mode')),
        h('div', { class: 'chip-row' },
          h('button', {
            type: 'button',
            disabled: Boolean(pf && !canNative),
            title: (pf && !canNative)
              ? (pf.native_block_reason || L('当前目标不支持原生续聊迁移', 'Native resume migration unavailable for this target'))
              : L('直接迁移并重写会话数据库/JSONL，在目标主机原位续聊', 'Rewrite and transfer native conversation state for lossless resume'),
            class: `chip sp-host-chip${mode === 'native' ? ' on' : ''}${(pf && !canNative) ? ' is-disallowed' : ''}`,
            onclick: () => {
              if (pf && !canNative) return;
              UI.drafts.set('sp/mig:mode', 'native');
              UI.drafts.set('sp/mig:suspend', '1');
              APP.schedule();
            },
          }, L('原生无损续聊 (Native)', 'Native Lossless Resume')),
          h('button', {
            type: 'button',
            title: L('生成包含上下文摘要与工作区状态的结构化交接包并在目标主机接力继续', 'Create a structured handoff packet with context and launch a continuation session'),
            class: `chip sp-host-chip${mode === 'handoff' ? ' on' : ''}`,
            onclick: () => {
              UI.drafts.set('sp/mig:mode', 'handoff');
              APP.schedule();
            },
          }, L('结构化交接 (Handoff)', 'Structured Handoff'))),
        (pf && !canNative && pf.native_block_reason)
          ? h('div', { class: 'muted', style: 'font-size:12px;margin-top:5px' }, pf.native_block_reason)
          : null),
      h('div', null,
        h('label', { class: 'lbl' }, L('代码同步方式', 'Code Sync')),
        h('div', { class: 'chip-row' },
          h('button', {
            type: 'button',
            disabled: Boolean(pf && !canRsync),
            title: (pf && !canRsync)
              ? (pf.rsync_block_reason || L('当前目标不可用 rsync 同步（无 SSH 通道或目录缺失）', 'rsync unavailable for this target'))
              : L('使用 rsync 增量同步工作区代码与 .git 历史（自动排除 target/node_modules 等产物）', 'Sync workspace & .git via rsync (excludes target/node_modules)'),
            class: `chip sp-host-chip${codeSync === 'rsync' ? ' on' : ''}${(pf && !canRsync) ? ' is-disallowed' : ''}`,
            onclick: () => {
              if (pf && !canRsync) return;
              UI.drafts.set('sp/mig:codeSync', 'rsync');
              APP.schedule();
            },
          }, L('rsync 智能同步代码', 'rsync Workspace Code')),
          h('button', {
            type: 'button',
            title: L('仅迁移会话状态/交接包，不同步代码目录（适合目标端已有代码仓库）', 'Migrate conversation state only without transferring code'),
            class: `chip sp-host-chip${codeSync === 'none' ? ' on' : ''}`,
            onclick: () => {
              UI.drafts.set('sp/mig:codeSync', 'none');
              APP.schedule();
            },
          }, L('仅迁移对话', 'Conversation Only'))),
        (pf && !canRsync && pf.rsync_block_reason)
          ? h('div', { class: 'muted', style: 'font-size:12px;margin-top:5px' }, pf.rsync_block_reason)
          : null),
      h('label', {
        class: `sp-create-dir-opt${mode === 'native' ? ' muted' : ''}`,
        title: mode === 'native'
          ? L('Native 模式迁移前必须先休眠源会话以确保日志落盘一致', 'Native migration requires suspending source session so state flushes cleanly')
          : L('可在目标主机就绪前先休眠源会话；源会话与源码始终保留以便回滚', 'Suspend source before migration while keeping source files for rollback'),
      },
      h('input', {
        type: 'checkbox',
        checked: suspendSource,
        disabled: mode === 'native',
        onchange: (e) => {
          UI.drafts.set('sp/mig:suspend', e.target.checked ? '1' : '0');
          APP.schedule();
        },
      }),
      L('迁移前休眠源会话（保留源码与原会话随时可回滚）', 'Suspend source session before migrating (keeps source files & history for rollback)')),
      h('details', { class: 'migrate-adv' },
        h('summary', null, L('高级选项（tmux 会话 / 窗口名 / 额外排除项）', 'Advanced options (tmux session / window / excludes)')),
        h('div', { class: 'stack-sm', style: 'margin-top:10px' },
          h('div', { class: 'migrate-adv-grid' },
            h('div', null,
              h('label', { class: 'lbl' }, L('目标 tmux 会话', 'Target tmux session')),
              field('sp/mig:tmuxSession', { class: 'inp mono', placeholder: L('默认自动分配', 'Auto-assigned') })),
            h('div', null,
              h('label', { class: 'lbl' }, L('目标窗口名', 'Target window name')),
              field('sp/mig:windowName', { class: 'inp mono', placeholder: L('默认沿用/顺延', 'Auto-named') }))),
          h('div', null,
            h('label', { class: 'lbl' }, L('额外 rsync 排除模式（逗号分隔）', 'Extra rsync excludes (comma-separated)')),
            field('sp/mig:excludes', { class: 'inp mono', placeholder: L('例如：*.log, tmp/, data/cache/', 'e.g. *.log, tmp/, data/cache/') })))),
      (Array.isArray(pf?.warnings) && pf.warnings.length > 0)
        ? h('div', { class: 'callout warn stack-xs' }, ...pf.warnings.map((w) => h('div', null, `⚠ ${w}`)))
        : null,
      UI.migrateErr ? h('div', { class: 'callout err' }, UI.migrateErr) : null),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeModal }),
      btn(L('开始转移', 'Start Migration'), {
        cls: 'primary',
        disabled: startDisabled,
        busyKey: 'migrate:start',
        onclick: onStart,
      })));
}

function isAgyOrchModelValue(modelId) {
  return isAgyOrchestratorModel(normalizeAgyModelIdClient(modelId));
}

function buildAgyOrchestratorPanel({
  mInfo,
  plannerModel,
  plannerEffort,
  executorModel,
  executorEffort,
  onUpdate,
}) {
  const nonOrchModels = (mInfo?.models || []).filter((m) => !isAgyOrchestratorModel(m.id));
  const candidates = nonOrchModels.length ? nonOrchModels : [
    { id: 'gemini-4-neon', label: 'Gemini Neon', efforts: ['low', 'medium', 'high', 'xhigh'] },
    { id: 'gemini-helium', label: 'Gemini Helium', efforts: ['low', 'medium', 'high', 'xhigh'] },
    { id: 'gemini-4-hydrogen', label: 'Gemini Hydrogen', efforts: ['low', 'medium', 'high', 'xhigh'] },
    { id: 'gemini-4-carbon', label: 'Gemini Carbon', efforts: ['low', 'medium', 'high'] },
    { id: 'claude-opus-5-5', label: 'Claude Opus 5.5', efforts: ['low', 'medium', 'high'] },
    { id: 'claude-sonnet-5-5', label: 'Claude Sonnet 5.5', efforts: ['low', 'medium', 'high'] },
  ];
  const clampEff = (modelId, curEff) => {
    const effs = effortsForModel({ models: candidates, efforts: mInfo?.efforts || ['low', 'medium', 'high'] }, modelId);
    if (!effs.length) return '';
    return effs.includes(curEff) ? curEff : (effs.includes('high') ? 'high' : effs[0]);
  };

  const renderRoleCard = (roleTitle, roleSub, curModel, curEff, selAttr, effAttr, applyChange) => {
    const modelOpts = candidates.map((m) => [m.id, m.label]);
    const effs = effortsForModel({ models: candidates, efforts: mInfo?.efforts || ['low', 'medium', 'high'] }, curModel);
    const effOpts = (effs.length ? effs : ['high']).map((e) => [e, effortLabel(e)]);
    const mSel = h('select', {
      class: 'inp',
      style: 'width:100%',
      'data-orch-sel': selAttr,
      onchange: (e) => {
        const nextM = e.target.value;
        const nextE = clampEff(nextM, curEff);
        applyChange(nextM, nextE);
      },
    }, ...modelOpts.map(([val, lbl]) => h('option', { value: val, selected: val === curModel }, lbl)));
    const eSel = h('select', {
      class: 'inp',
      style: 'width:100%',
      'data-orch-eff': effAttr,
      onchange: (e) => applyChange(curModel, e.target.value),
    }, ...effOpts.map(([val, lbl]) => h('option', { value: val, selected: val === curEff }, lbl)));

    return h('div', { class: 'orch-role-card' },
      h('div', { class: 'orch-role-title' },
        h('span', null, roleTitle),
        span('orch-role-sub', roleSub)),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('模型', 'Model')),
        mSel),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('思考强度', 'Reasoning Effort')),
        eSel));
  };

  return h('div', { class: 'opt-panel orch-panel' },
    h('div', { class: 'orch-panel-head' },
      h('label', { class: 'lbl', style: 'margin:0' }, L('AGY Orchestrator 双模型配置', 'AGY Orchestrator Dual-Model')),
      h('span', { class: 'muted', style: 'font-size:11.5px' }, L('分别指定规划思考模型与实际执行模型及强度', 'Separate Planner & Executor models and efforts'))),
    h('div', { class: 'opt-grid' },
      renderRoleCard(
        L('Planner · 思考模型', 'Planner'),
        L('方案规划', 'Planning'),
        plannerModel,
        plannerEffort,
        'planner-model',
        'planner-effort',
        (nextM, nextE) => onUpdate({
          plannerModel: nextM,
          plannerEffort: nextE,
          executorModel,
          executorEffort,
        }),
      ),
      renderRoleCard(
        L('Executor · 干活模型', 'Executor'),
        L('代码执行', 'Execution'),
        executorModel,
        executorEffort,
        'executor-model',
        'executor-effort',
        (nextM, nextE) => onUpdate({
          plannerModel,
          plannerEffort,
          executorModel: nextM,
          executorEffort: nextE,
        }),
      )));
}

function computeModelSwitchModalSig() {
  const sid = UI.modelSwitchSessionId || '';
  const s = sid ? S.sessions.get(sid) : null;
  const hid = s ? hostOf(s) : 'local';
  const mInfo = s ? modelsForAgent(sessionAgentId(s), hid) : null;
  const modelIdsSig = (mInfo?.models || []).map((m) => m.id).join(',');
  return [
    getLang(),
    sid,
    s?.state || '',
    s?.model || '',
    s?.effort || '',
    s?.service_tier || '',
    s?.agy_orchestrator ? `${s.agy_orchestrator.planner_model}:${s.agy_orchestrator.planner_effort || ''}->${s.agy_orchestrator.executor_model}:${s.agy_orchestrator.executor_effort || ''}` : '',
    modelIdsSig,
    S.modelsLoading.has(hid) ? 1 : 0,
    draft('ms:modelSel'),
    draft('ms:modelCustom'),
    draft('ms:effort'),
    draft('ms:speed'),
    draft('ms:orchPlannerModel'),
    draft('ms:orchPlannerEff'),
    draft('ms:orchExecModel'),
    draft('ms:orchExecEff'),
    draft('ms:saveGlobal', '0'),
    UI.modelSwitchErr || '',
    UI.modelSwitchNeedsFresh ? 1 : 0,
    UI.busy.has(`switch-model:${sid}`) ? 1 : 0,
    UI.busy.has(`key:${sid}`) ? 1 : 0,
  ].join('|');
}

function modelSwitchModalBody() {
  const sid = UI.modelSwitchSessionId || '';
  const s = sid ? S.sessions.get(sid) : null;
  if (!s) {
    return h('div', { class: 'modal-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      h('div', { class: 'modal-head' }, h('h3', null, L('切换模型', 'Switch Model')), btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
      h('div', { class: 'modal-body' }, emptyState(L('会话不存在', 'Session not found'), L('当前会话可能已关闭。', 'This session is no longer active.'))));
  }

  const ag = s.custom_agent ? s.custom_agent : (s.agent || 'claude');
  const hid = hostOf(s);
  const mInfo = modelsForAgent(ag, hid);
  let curSel = draft('ms:modelSel', mInfo.default || '');
  if (curSel === '__custom__') {
    const customId = draft('ms:modelCustom').trim();
    const matched = customId && (
      (ag === 'dsh' && !s.custom_agent ? matchDshCatalogModel(mInfo, customId) : null)
      || (mInfo.models || []).find((m) => String(m.id || '').toLowerCase() === customId.toLowerCase())
    );
    if (matched) {
      curSel = matched.id;
      UI.drafts.set('ms:modelSel', matched.id);
      UI.drafts.delete('ms:modelCustom');
    }
  }
  const effs = effortsForModel(mInfo, curSel);
  const fixedEffort = effs.length === 0;
  const isOrch = ag === 'agy' && !s.custom_agent && isAgyOrchestratorModel(curSel === '__custom__' ? draft('ms:modelCustom') : curSel);
  let curEff = draft('ms:effort', mInfo.default_effort || '');
  if (!fixedEffort && !effs.includes(curEff)) {
    curEff = effs.includes(mInfo.default_effort) ? mInfo.default_effort : effs[0];
    UI.drafts.set('ms:effort', curEff);
  }
  const speedTiers = ag === 'codex' && !s.custom_agent ? speedTiersForModel(mInfo, curSel) : [];
  let curSpeed = ag === 'codex' && !s.custom_agent ? (draft('ms:speed') || mInfo.default_speed_tier || 'default') : '';
  if (ag === 'codex' && !s.custom_agent && !speedTiers.includes(curSpeed)) {
    curSpeed = speedTiers.includes('fast') && curSpeed === 'ultrafast' ? 'fast' : 'default';
    UI.drafts.set('ms:speed', curSpeed);
  }

  const isBusyState = s.state === 'working' || s.state === 'needs_permission';
  const busy = UI.busy.has(`switch-model:${sid}`);
  const modelDisp = sessionModelDisplay(s);
  const targetModelVal = curSel === '__custom__' ? draft('ms:modelCustom').trim() : String(curSel || '').trim();
  const targetServiceTier = ag === 'codex' && !s.custom_agent ? (curSpeed === 'fast' ? 'priority' : curSpeed) : '';

  const curIsOrch = ag === 'agy' && !s.custom_agent && isAgyOrchestratorModel(s.model);
  const curBase = ag === 'agy' && !s.custom_agent ? modelBaseOf(normalizeAgyModelIdClient(s.model), s.effort) : String(s.model || '');
  const targetBase = ag === 'agy' && !s.custom_agent ? modelBaseOf(normalizeAgyModelIdClient(targetModelVal), curEff) : targetModelVal;

  const canSaveGlobal = (ag === 'agy' || ag === 'codex') && !s.custom_agent && hid === 'local';
  const saveGlobalChecked = canSaveGlobal && draft('ms:saveGlobal', '0') === '1';

  const curCodexTier = ag === 'codex' ? ((s.service_tier === 'fast' || s.service_tier === 'priority') ? 'priority' : (s.service_tier || 'default')) : '';
  const targetCodexModelObj = ag === 'codex' ? (mInfo.models || []).find((m) => String(m.id || '').toLowerCase() === targetModelVal.toLowerCase()) : null;
  const codexDefaultEff = targetCodexModelObj?.default_effort ? String(targetCodexModelObj.default_effort).toLowerCase() : '';
  const codexModelChanged = ag === 'codex' && targetModelVal && targetModelVal !== String(s.model || '');
  const codexTierChanged = ag === 'codex' && targetServiceTier !== curCodexTier;
  const codexCanHotModel = ag === 'codex' && !s.custom_agent && codexModelChanged && !codexTierChanged && (!curEff || (codexDefaultEff && curEff.toLowerCase() === codexDefaultEff));
  const codexCanHotFast = ag === 'codex' && !s.custom_agent && !codexModelChanged && (!curEff || curEff === String(s.effort || '')) && codexTierChanged && saveGlobalChecked && Boolean(s.service_tier) && ((curCodexTier === 'default' && targetServiceTier === 'priority') || (curCodexTier === 'priority' && targetServiceTier === 'default'));

  let hintCls = 'model-switch-hint';
  let hintText = '';
  if (s.state === 'suspended') {
    hintText = L(
      '会话当前处于休眠状态：本次修改仅更新保存的唤醒配置（不影响其他会话），下次唤醒时立即以新模型启动。',
      'Session is suspended: updates stored wake configuration only; applied on next Wake.',
    );
  } else if (!s.custom_agent && (ag === 'claude' || ag === 'dsh')) {
    hintCls += ' is-hot';
    hintText = L(
      '原地热切换（0 重启）：将在原终端注入 /model 与 /effort 斜杠命令，即时生效并完整保留当前会话与上下文。',
      'Live in-place switch (zero restart): dispatches /model & /effort directly into the active session.',
    );
  } else if (!s.custom_agent && ag === 'agy' && !curIsOrch && !isOrch && curBase && targetBase && curBase.toLowerCase() === targetBase.toLowerCase()) {
    hintCls += ' is-hot';
    hintText = L(
      '原地热切换（0 重启）：同一模型调整思考强度将直接发送 /effort，不重启 AGY 进程。',
      'Live in-place switch (zero restart): changing effort on the same AGY model dispatches /effort in-place.',
    );
  } else if (codexCanHotModel) {
    hintCls += ' is-hot';
    hintText = L(
      '原地热切换（0 重启）：目标思考强度与该 Codex 模型默认值一致，将直接注入 /model 立即生效且不改写全局配置。',
      'Live in-place switch (zero restart): target effort matches this Codex model default; dispatches /model in-place.',
    );
  } else if (codexCanHotFast) {
    hintCls += ' is-hot';
    hintText = L(
      '原地热切换（0 重启）：将直接发送 /fast 切换 Fast 档位并同步更新 ~/.codex/config.toml。',
      'Live in-place switch (zero restart): dispatches /fast and updates ~/.codex/config.toml.',
    );
  } else {
    hintCls += ' is-resume';
    hintText = L(
      '无损原地恢复（仅对当前会话生效）：Starfane 将优雅暂停并通过原会话 ID 带着新模型原地恢复，不修改本机全局默认配置。',
      'Lossless in-place resume (session-only): gracefully suspends and resumes this exact conversation ID with the new model.',
    );
  }

  const modelOpts = [...mInfo.models.map((m) => [m.id, m.label]), ['__custom__', L('自定义模型…', 'Custom model…')]];
  const effortOpts = isOrch
    ? [['', L('固定配置（下方双模型）', 'Fixed (dual-model below)')]]
    : (fixedEffort ? [['', L('固定配置', 'Fixed')]] : effs.map((e) => [e, effortLabel(e)]));

  const modelSelEl = h('select', {
    class: 'inp',
    style: 'width:100%',
    'data-ms-field': 'model',
    onchange: (e) => {
      const nextM = e.target.value;
      UI.drafts.set('ms:modelSel', nextM);
      const nextEffs = effortsForModel(mInfo, nextM);
      let nextEff = draft('ms:effort', mInfo.default_effort);
      if (!nextEffs.length) nextEff = '';
      else if (!nextEffs.includes(nextEff)) nextEff = nextEffs.includes(mInfo.default_effort) ? mInfo.default_effort : nextEffs[0];
      UI.drafts.set('ms:effort', nextEff);
      if (ag === 'codex') {
        const tiers = speedTiersForModel(mInfo, nextM);
        let nextTier = draft('ms:speed') || mInfo.default_speed_tier || 'default';
        if (!tiers.includes(nextTier)) nextTier = tiers.includes('fast') && nextTier === 'ultrafast' ? 'fast' : 'default';
        UI.drafts.set('ms:speed', nextTier);
      }
      UI.modelSwitchErr = '';
      UI.modelSwitchNeedsFresh = false;
      APP.schedule();
    },
  }, ...modelOpts.map(([val, lbl]) => h('option', { value: val, selected: val === curSel }, lbl)));

  const effortSelEl = h('select', {
    class: 'inp',
    style: 'width:100%',
    disabled: fixedEffort,
    'data-ms-field': 'effort',
    onchange: (e) => {
      UI.drafts.set('ms:effort', e.target.value);
      UI.modelSwitchErr = '';
      APP.schedule();
    },
  }, ...effortOpts.map(([val, lbl]) => h('option', { value: val, selected: val === (fixedEffort ? '' : curEff) }, lbl)));

  const customInpEl = curSel === '__custom__'
    ? field('ms:modelCustom', { class: 'inp sm mono', placeholder: L('输入完整模型 ID', 'Enter exact model ID'), autocomplete: 'off' })
    : null;
  let applyBtnEl = null;
  if (customInpEl) {
    customInpEl.addEventListener('input', () => {
      if (applyBtnEl) {
        applyBtnEl.disabled = busy || isBusyState || !customInpEl.value.trim();
      }
    });
  }

  const fallbackOrchExec = ag === 'agy'
    ? defaultAgyOrchestratorExecModel((mInfo.models || []).filter((m) => !isAgyOrchestratorModel(m.id)), mInfo.default_orchestrator)
    : 'gemini-helium';
  let agentExtraPanel = null;
  if (isOrch) {
    const defOrch = mInfo.default_orchestrator || {};
    const pM = draft('ms:orchPlannerModel', defOrch.planner_model || 'gemini-4-neon');
    const pE = draft('ms:orchPlannerEff', defOrch.planner_effort || 'xhigh');
    const eM = draft('ms:orchExecModel', fallbackOrchExec);
    const eE = draft('ms:orchExecEff', defOrch.executor_effort || 'high');
    agentExtraPanel = buildAgyOrchestratorPanel({
      mInfo,
      plannerModel: pM,
      plannerEffort: pE,
      executorModel: eM,
      executorEffort: eE,
      onUpdate: (next) => {
        UI.drafts.set('ms:orchPlannerModel', next.plannerModel);
        UI.drafts.set('ms:orchPlannerEff', next.plannerEffort);
        UI.drafts.set('ms:orchExecModel', next.executorModel);
        UI.drafts.set('ms:orchExecEff', next.executorEffort);
        UI.modelSwitchErr = '';
        APP.schedule();
      },
    });
  } else if (ag === 'codex' && !s.custom_agent) {
    const speedOpts = [
      ['default', L('标准速度 (Default)', 'Standard (Default)')],
      ...(speedTiers.includes('fast') ? [['fast', L('Fast · 快速 (/fast · 2x)', 'Fast · Priority (/fast · 2x)')]] : []),
      ...(speedTiers.includes('ultrafast') ? [['ultrafast', L('Ultrafast · 极速 (/ultrafast)', 'Ultrafast (/ultrafast)')]] : []),
    ];
    const speedSel = h('select', {
      class: 'inp',
      style: 'width:100%',
      'data-ms-field': 'speed',
      onchange: (e) => {
        UI.drafts.set('ms:speed', e.target.value);
        UI.modelSwitchErr = '';
        APP.schedule();
      },
    }, ...speedOpts.map(([val, lbl]) => h('option', { value: val, selected: val === curSpeed }, lbl)));
    const ultrafastModel = (mInfo.models || []).find((m) => Array.isArray(m.speed_tiers) && m.speed_tiers.includes('ultrafast'));
    const canPresetUltrafast = Boolean(ultrafastModel || speedTiers.includes('ultrafast'));
    agentExtraPanel = h('div', { class: 'opt-panel' },
      h('div', { class: 'opt-grid', style: 'align-items:end' },
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('服务速度档位（Codex service_tier）', 'Speed Tier (Codex service_tier)')),
          speedSel),
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('快捷性能预设', 'Quick Presets')),
          h('div', { class: 'chips' },
            canPresetUltrafast ? h('button', {
              type: 'button',
              class: `chip${curSpeed === 'ultrafast' ? ' on' : ''}`,
              onclick: () => {
                const tm = speedTiers.includes('ultrafast') ? curSel : (ultrafastModel?.id || curSel);
                const ne = effortsForModel(mInfo, tm);
                const pickedE = ne.includes(curEff) ? curEff : (ne.includes(mInfo.default_effort) ? mInfo.default_effort : (ne[0] || ''));
                UI.drafts.set('ms:modelSel', tm);
                UI.drafts.set('ms:effort', pickedE);
                UI.drafts.set('ms:speed', 'ultrafast');
                APP.schedule();
              },
            }, L('/ultrafast 极速', '/ultrafast')) : null,
            h('button', {
              type: 'button',
              class: `chip${curEff === 'ultra' && curSpeed === 'fast' ? ' on' : ''}`,
              onclick: () => {
                const ultraM = speedTiers.includes('fast') && effortsForModel(mInfo, curSel).includes('ultra')
                  ? curSel
                  : ((mInfo.models || []).find((m) => Array.isArray(m.efforts) && m.efforts.includes('ultra') && Array.isArray(m.speed_tiers) && m.speed_tiers.includes('fast'))?.id || curSel);
                const ne = effortsForModel(mInfo, ultraM);
                const pickedE = ne.includes('ultra') ? 'ultra' : (ne[ne.length - 1] || '');
                const nt = speedTiersForModel(mInfo, ultraM);
                UI.drafts.set('ms:modelSel', ultraM);
                UI.drafts.set('ms:effort', pickedE);
                UI.drafts.set('ms:speed', nt.includes('fast') ? 'fast' : 'default');
                APP.schedule();
              },
            }, 'Ultra + Fast')))));
  }

  const submitSwitch = (allowFresh = false) => {
    if (!targetModelVal) {
      UI.modelSwitchErr = L('请选择或输入目标模型。', 'Please select or enter a target model.');
      APP.schedule();
      return;
    }
    const payload = {
      model: targetModelVal,
      effort: (!fixedEffort && curEff) ? curEff : undefined,
      service_tier: ag === 'codex' && !s.custom_agent && targetServiceTier ? targetServiceTier : undefined,
      agy_orchestrator: isOrch ? {
        planner_model: draft('ms:orchPlannerModel', 'gemini-4-neon'),
        planner_effort: draft('ms:orchPlannerEff', 'xhigh'),
        executor_model: draft('ms:orchExecModel', fallbackOrchExec),
        executor_effort: draft('ms:orchExecEff', 'high'),
      } : undefined,
      allow_fresh: allowFresh,
      save_global_default: saveGlobalChecked,
    };
    switchSessionModelApi(sid, payload);
  };

  applyBtnEl = btn(L('应用切换', 'Apply Switch'), {
    cls: 'primary',
    disabled: busy || isBusyState || !targetModelVal,
    busyKey: `switch-model:${sid}`,
    onclick: () => submitSwitch(false),
  });

  return h('div', { class: 'modal-shell' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('切换会话模型与思考强度', 'Switch Model & Effort')),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      h('div', { class: 'model-switch-sum' },
        agentTag(s),
        h('span', { class: 'model-switch-sum-name trunc' }, sessionLabel(s)),
        isRemoteHost(hid) ? span('tag', hostDisplayName(hid, s)) : null,
        modelDisp.label ? span('tag mono', modelDisp.label) : null),
      isBusyState ? h('div', { class: 'rewind-tier-warn has-action' },
        h('span', { class: 'rewind-tier-warn-msg' },
          L('会话当前正在生成中或等待权限确认；请先中断当前轮次或等待空闲后再切换模型。',
            'Session is busy or awaiting permission; interrupt or wait for Idle before switching models.')),
        btn(L('Esc 中断', 'Esc Interrupt'), {
          cls: 'sm rewind-esc-btn',
          busyKey: `key:${sid}`,
          onclick: () => sendSessionKeyApi(sid, ['Escape']),
        })) : null,
      h('div', { class: 'opt-grid' },
        h('div', { class: 'stack-xs' },
          h('div', { class: 'row', style: 'justify-content:space-between;align-items:center;gap:6px' },
            h('label', { class: 'lbl', style: 'margin:0' }, L('目标模型', 'Target Model')),
            h('button', {
              type: 'button',
              class: 'btn ghost xs',
              style: 'padding:1px 6px;font-size:11px',
              disabled: S.modelsLoading.has(hid),
              title: L('从该主机重新拉取最新可用模型列表', 'Refresh available models from this host'),
              onclick: () => loadModels(hid, { force: true }),
            }, S.modelsLoading.has(hid) ? '…' : L('↻ 刷新', '↻ Refresh'))),
          modelSelEl,
          customInpEl),
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('思考强度', 'Reasoning Effort')),
          effortSelEl)),
      agentExtraPanel,
      h('div', { class: hintCls }, hintText),
      canSaveGlobal ? h('label', { class: 'model-switch-global-opt' },
        h('input', {
          type: 'checkbox',
          checked: saveGlobalChecked,
          onchange: (e) => {
            UI.drafts.set('ms:saveGlobal', e.target.checked ? '1' : '0');
            APP.schedule();
          },
        }),
        h('span', null, ag === 'codex'
          ? L(
              '同步设为本机 Codex 全局默认 (~/.codex/config.toml)',
              'Also save as local Codex global default (~/.codex/config.toml)',
            )
          : L(
              '同步设为本机 AGY 全局默认 (~/.gemini/antigravity-cli/settings.json)',
              'Also save as local AGY global default (~/.gemini/antigravity-cli/settings.json)',
            ))) : null,
      UI.modelSwitchErr ? h('div', { class: 'callout err stack-xs' },
        h('div', null, UI.modelSwitchErr),
        UI.modelSwitchNeedsFresh ? h('div', null, btn(L('以新模型重启空白会话（不保留旧上下文）', 'Relaunch fresh with new model (discards blank pane)'), {
          cls: 'sm',
          disabled: busy || isBusyState,
          onclick: () => submitSwitch(true),
        })) : null) : null),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeModal }),
      applyBtnEl));
}

const BRIDGE_PRESETS = [
  { id: 'todesk', label: 'ToDesk', exec: ['ssh', '-o', 'ProxyCommand=nc 127.0.0.1 2222', 'user@localhost', 'sh', '-s'] },
  { id: 'sunlogin', label: '向日葵', exec: ['ssh', '-o', 'ProxyCommand=nc 127.0.0.1 2223', 'user@localhost', 'sh', '-s'] },
  { id: 'uuremote', label: 'UU远程', exec: ['ssh', '-o', 'ProxyCommand=nc 127.0.0.1 2224', 'user@localhost', 'sh', '-s'] },
  { id: 'cloudflared', label: 'Cloudflared', exec: ['ssh', '-o', 'ProxyCommand=cloudflared access ssh --hostname %h', 'user@ssh.example.com', 'sh', '-s'] },
  { id: 'frp', label: 'FRP', exec: ['ssh', '-p', '6000', 'user@frp.example.com', 'sh', '-s'] },
  { id: 'custom', label: '自定义', exec: ['ssh', 'user@host', 'sh', '-s'] },
];

function computeMachineModalSig() {
  const mm = UI.machineModal;
  const pf = mm.preflight;
  const pfSig = pf
    ? `${pf.reachable ? 1 : 0}:${pf.rtt_ms ?? ''}:${pf.hostname || ''}:${pf.tmux_version || ''}:${pf.zellij_version || ''}:${(pf.detected_agents || []).join(',')}:${pf.skills_count ?? ''}:${pf.auth_ok ?? ''}:${pf.error || ''}:${(pf.warnings || []).length}`
    : '';
  const candSig = (S.sshCandidates || []).map((c) => `${c.alias}:${c.already_added ? 1 : 0}`).join(',');
  const selSig = [...(mm.sshSelected || [])].sort().join(',');
  const cfgSig = mm.mode === 'edit'
    ? (S.hostConfigs || []).find((c) => c.id === mm.editHostId)?.display_name ?? ''
    : '';
  return [
    'machine',
    getLang(),
    mm.mode,
    mm.editHostId,
    mm.kind,
    mm.advancedOpen ? 1 : 0,
    mm.confirmDelete ? 1 : 0,
    mm.preflightBusy ? 1 : 0,
    mm.batchBusy ? 1 : 0,
    mm.err,
    mm.batchMsg,
    pfSig,
    S.hostConfigsState,
    S.sshCandidatesState,
    S.sshCandidatesErr,
    candSig,
    selSig,
    cfgSig,
    draft('mach:bridge_provider', ''),
    draft('mach:enabled', '1'),
    draft('mach:clear_token', '0'),
    draft('mach:has_token', '0'),
    UI.busy.has('machine:save') ? 1 : 0,
    UI.busy.has(`machine:del:${mm.editHostId}`) ? 1 : 0,
    mm._fillRev || 0,
  ].join('|');
}

function parseLinesOrSpaceArgs(raw) {
  const t = String(raw || '').trim();
  if (!t) return [];
  if (t.includes('\n')) {
    return t.split('\n').map((s) => s.trim()).filter(Boolean);
  }
  return t.split(/\s+/).filter(Boolean);
}

function collectMachinePayload(isEdit) {
  const mm = UI.machineModal;
  const kind = mm.kind || 'ssh';
  const idVal = isEdit ? mm.editHostId : draft('mach:id', '').trim();
  const displayName = draft('mach:display_name', '').trim();
  const payload = {
    kind,
    display_name: displayName || null,
    enabled: draft('mach:enabled', '1') !== '0',
    ssh_target: draft('mach:ssh_target', '').trim(),
    ssh_args: parseLinesOrSpaceArgs(draft('mach:ssh_args', '')),
    connect_timeout_secs: Math.max(1, Number.parseInt(draft('mach:connect_timeout_secs', '5'), 10) || 5),
    compression: draft('mach:compression', '1') !== '0',
    push_watch: draft('mach:push_watch', '1') !== '0',
    tmux_bin: draft('mach:tmux_bin', 'tmux').trim() || 'tmux',
    tmux_socket: draft('mach:tmux_socket', '').trim(),
    zellij_enabled: draft('mach:zellij_enabled', '1') !== '0',
    zellij_bin: draft('mach:zellij_bin', 'zellij').trim() || 'zellij',
    include_shell_panes: draft('mach:include_shell_panes', '0') === '1',
    auto_restore_on_reboot: draft('mach:auto_restore_on_reboot', '0') === '1',
    endpoints: String(draft('mach:endpoints', '') || '').split('\n').map((s) => s.trim()).filter(Boolean),
    token_env: draft('mach:token_env', '').trim(),
    bridge_provider: draft('mach:bridge_provider', 'custom').trim() || 'custom',
    exec_cmd: parseLinesOrSpaceArgs(draft('mach:exec_cmd', '')),
  };
  if (!isEdit) payload.id = idVal;
  const tokVal = draft('mach:token', '').trim();
  if (draft('mach:clear_token', '0') === '1') {
    payload.clear_token = true;
  } else if (tokVal) {
    payload.token = tokVal;
  }
  const own = draft('mach:notify_ownership', '').trim();
  payload.notify_ownership = own === 'hub' || own === 'node_local' ? own : null;
  const suspRaw = draft('mach:auto_suspend_idle_mins', '').trim();
  if (suspRaw === '') {
    payload.auto_suspend_idle_mins = null;
  } else {
    const n = Number.parseInt(suspRaw, 10);
    payload.auto_suspend_idle_mins = Number.isFinite(n) && n >= 0 ? n : null;
  }
  return payload;
}

function renderPreflightReportCard(pf) {
  if (!pf) return null;
  const badges = [];
  if (pf.hostname) badges.push(span('tag mono', `${L('主机', 'Host')}: ${pf.hostname}`));
  if (pf.os) badges.push(span('tag mono', pf.os));
  if (pf.tmux_version) badges.push(span('tag ok mono', pf.tmux_version));
  if (pf.zellij_version) badges.push(span('tag ok mono', pf.zellij_version));
  if (pf.peer_version) badges.push(span('tag ok mono', `starfaned ${pf.peer_version}`));
  if (pf.auth_ok === true) badges.push(span('tag ok', L('鉴权通过', 'Auth OK')));
  if (pf.auth_ok === false) badges.push(span('tag err', L('鉴权失败', 'Auth Failed')));
  if (Array.isArray(pf.detected_agents) && pf.detected_agents.length) {
    badges.push(span('tag info mono', `Agents: ${pf.detected_agents.join(', ')}`));
  }
  if (typeof pf.skills_count === 'number') {
    badges.push(span('tag', L(`Skills: ${pf.skills_count} 个`, `Skills: ${pf.skills_count}`)));
  }
  return h('div', { class: `machine-pf-card ${pf.reachable ? 'is-ok' : 'is-err'}` },
    h('div', { class: 'machine-pf-head' },
      h('span', { class: 'machine-pf-status' },
        pf.reachable
          ? L('连接与环境探测通过', 'Connection & Environment OK')
          : L('连接探测失败', 'Connection Failed')),
      typeof pf.rtt_ms === 'number' ? span('tag mono tabular', `${pf.rtt_ms} ms`) : null,
      pf.active_endpoint ? span('tag mono', pf.active_endpoint) : null),
    pf.error ? h('div', { class: 'machine-pf-err mono' }, pf.error) : null,
    badges.length ? h('div', { class: 'machine-pf-tags' }, ...badges) : null,
    Array.isArray(pf.warnings) && pf.warnings.length
      ? h('div', { class: 'machine-pf-warns' }, ...pf.warnings.map((w) => h('div', { class: 'machine-pf-warn-item' }, `⚠ ${w}`)))
      : null);
}

function machineModalBody() {
  const mm = UI.machineModal;
  const isEdit = mm.mode === 'edit';
  const kind = mm.kind || 'ssh';
  const saveBusy = UI.busy.has('machine:save');
  const delBusy = isEdit && UI.busy.has(`machine:del:${mm.editHostId}`);
  const anyBusy = saveBusy || delBusy || mm.batchBusy;

  const setDraft = (k, val) => UI.drafts.set(`mach:${k}`, val);

  const modeTabs = [
    { id: 'ssh', label: L('SSH 直连', 'SSH Direct'), sub: L('零安装 · 推荐', 'Zero-install') },
    { id: 'peer', label: L('Peer 节点', 'Peer Daemon'), sub: L('完整双端 SSE', 'Full SSE') },
    { id: 'bridge', label: L('Bridge 通道', 'Bridge Exec'), sub: L('ToDesk / FRP / CF', 'Tunnel Exec') },
  ];

  // Selectable ~/.ssh/config candidate panel (Add + SSH mode)
  let sshCandidatesSection = null;
  if (!isEdit && kind === 'ssh') {
    const allCands = Array.isArray(S.sshCandidates) ? S.sshCandidates : [];
    const availCands = allCands.filter((c) => !c.already_added);
    const selectedCands = availCands.filter((c) => mm.sshSelected.has(c.alias));
    const listWrap = h('div', { class: 'ssh-cand-list' });
    const applyFilter = (qText) => {
      const q = String(qText || '').trim().toLowerCase();
      for (const row of listWrap.querySelectorAll('[data-ssh-cand-row]')) {
        const hay = row.dataset.hay || '';
        row.classList.toggle('ws-hidden', Boolean(q) && !hay.includes(q));
      }
    };

    if (S.sshCandidatesState === 'loading' && !allCands.length) {
      listWrap.append(h('div', { class: 'dim', style: 'font-size:12px;padding:10px' }, L('正在扫描本机 ~/.ssh/config ...', 'Scanning ~/.ssh/config...')));
    } else if (S.sshCandidatesState === 'err') {
      listWrap.append(h('div', { class: 'callout err', style: 'font-size:12px' }, S.sshCandidatesErr || L('读取 ~/.ssh/config 失败', 'Failed to read ~/.ssh/config')));
    } else if (!allCands.length) {
      listWrap.append(h('div', { class: 'dim', style: 'font-size:12px;padding:10px' }, L('未在 ~/.ssh/config 中发现可导入的 Host 别名，可直接填写下方表单。', 'No importable aliases found in ~/.ssh/config; fill the form below.')));
    } else {
      const curQ = String(mm.sshSearch || '').trim().toLowerCase();
      for (const c of allCands) {
        const meta = [
          c.user && c.hostname ? `${c.user}@${c.hostname}` : (c.hostname || c.user || ''),
          c.port && c.port !== 22 ? `:${c.port}` : '',
        ].join('');
        const hay = `${c.alias} ${c.hostname || ''} ${c.user || ''} ${c.proxy_jump || ''}`.toLowerCase();
        const checked = !c.already_added && mm.sshSelected.has(c.alias);
        const row = h('div', {
          class: `ssh-cand-row${c.already_added ? ' is-added' : ''}${checked ? ' is-picked' : ''}${curQ && !hay.includes(curQ) ? ' ws-hidden' : ''}`,
          'data-ssh-cand-row': c.alias,
          'data-hay': hay,
        },
          h('input', {
            type: 'checkbox',
            checked: c.already_added || checked,
            disabled: c.already_added || anyBusy,
            'aria-label': L(`选择 ${c.alias}`, `Select ${c.alias}`),
            onchange: (e) => {
              if (c.already_added) return;
              if (e.target.checked) mm.sshSelected.add(c.alias);
              else mm.sshSelected.delete(c.alias);
              APP.schedule();
            },
          }),
          h('div', { class: 'ssh-cand-info' },
            h('div', { class: 'ssh-cand-alias mono' }, c.alias),
            meta || c.proxy_jump ? h('div', { class: 'ssh-cand-meta mono' },
              meta,
              c.proxy_jump ? ` · via ${c.proxy_jump}` : '') : null),
          c.already_added
            ? span('tag ok', L('已添加', 'Added'))
            : btn(L('填入表单', 'Fill Form'), {
              cls: 'xs ghost',
              disabled: anyBusy,
              onclick: () => {
                setDraft('id', c.suggested_id);
                setDraft('display_name', c.suggested_display_name || c.alias);
                setDraft('ssh_target', c.alias);
                mm.preflight = null;
                mm.err = '';
                mm._fillRev = (mm._fillRev || 0) + 1;
                APP.schedule();
              },
            }));
        listWrap.append(row);
      }
    }

    const searchInp = h('input', {
      type: 'search',
      class: 'inp sm ssh-cand-search',
      placeholder: L('筛选 Host 别名 / IP / 跳板机...', 'Filter alias / IP / ProxyJump...'),
      value: mm.sshSearch || '',
      oninput: (e) => {
        mm.sshSearch = e.target.value;
        applyFilter(mm.sshSearch);
      },
    });

    sshCandidatesSection = h('div', { class: 'ssh-cand-panel' },
      h('div', { class: 'ssh-cand-head' },
        h('div', { class: 'stack-xs', style: 'gap:2px' },
          h('div', { class: 'ssh-cand-title' },
            L('从 ~/.ssh/config 选择导入', 'Import from ~/.ssh/config'),
            allCands.length ? span('tag tabular', `${availCands.length}/${allCands.length}`) : null),
          h('div', { class: 'dim', style: 'font-size:11.5px' },
            L('只读解析别名（不碰私钥/密码）。勾选要加入的机器批量导入，或点「填入表单」自定义并测试。',
              'Read-only alias scan (never touches keys). Check hosts to import, or click Fill Form to test first.'))),
        h('div', { class: 'row-nowrap', style: 'gap:6px;flex-shrink:0' },
          searchInp,
          btn(L('刷新', 'Refresh'), {
            cls: 'xs ghost',
            disabled: S.sshCandidatesState === 'loading',
            onclick: () => loadSshCandidatesApi({ silent: false }),
          }))),
      listWrap,
      selectedCands.length ? h('div', { class: 'ssh-cand-batch-bar' },
        h('span', { class: 'ssh-cand-batch-cnt' },
          L(`已勾选 ${selectedCands.length} 台机器`, `${selectedCands.length} host(s) selected`)),
        h('div', { class: 'row-nowrap', style: 'gap:6px' },
          btn(L('清空勾选', 'Clear'), {
            cls: 'xs ghost',
            disabled: mm.batchBusy,
            onclick: () => { mm.sshSelected.clear(); APP.schedule(); },
          }),
          btn(L(`导入所选 (${selectedCands.length})`, `Import Selected (${selectedCands.length})`), {
            cls: 'xs primary',
            disabled: anyBusy,
            onclick: () => batchAddSshCandidatesApi(selectedCands),
          }))) : null);
  }

  // Primary inputs by mode
  const idInp = h('input', {
    type: 'text',
    class: 'inp mono',
    name: 'machine-id',
    value: draft('mach:id', ''),
    disabled: isEdit || anyBusy,
    placeholder: L('例如 gpu-box（仅字母数字 . _ -）', 'e.g. gpu-box (ASCII a-z0-9._-)'),
    oninput: (e) => setDraft('id', e.target.value),
  });
  const nameInp = h('input', {
    type: 'text',
    class: 'inp',
    name: 'machine-display-name',
    value: draft('mach:display_name', ''),
    disabled: anyBusy,
    placeholder: L('可选，例如 实验室 A100', 'Optional friendly name'),
    oninput: (e) => setDraft('display_name', e.target.value),
  });

  let modeSpecificFields = null;
  if (kind === 'ssh') {
    modeSpecificFields = h('div', { class: 'stack-xs' },
      h('label', { class: 'lbl', style: 'margin:0' }, L('SSH 目标 (ssh_target)', 'SSH Target (ssh_target)')),
      h('input', {
        type: 'text',
        class: 'inp mono',
        name: 'machine-ssh-target',
        value: draft('mach:ssh_target', ''),
        disabled: anyBusy,
        placeholder: L('~/.ssh/config 别名 或 user@host', '~/.ssh/config alias or user@host'),
        oninput: (e) => setDraft('ssh_target', e.target.value),
      }),
      h('div', { class: 'dim', style: 'font-size:11.5px' },
        L('零安装直连：仅需远端有 tmux 或 zellij，且本机可免密 SSH 登录。',
          'Zero-install direct SSH: requires tmux or zellij on remote and passwordless SSH.')));
  } else if (kind === 'peer') {
    const hasTok = draft('mach:has_token', '0') === '1';
    const clearTok = draft('mach:clear_token', '0') === '1';
    modeSpecificFields = h('div', { class: 'stack-sm' },
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('Peer 地址列表 (endpoints，每行一个)', 'Peer Endpoints (one URL per line)')),
        h('textarea', {
          class: 'inp mono',
          rows: 2,
          name: 'machine-endpoints',
          value: draft('mach:endpoints', ''),
          disabled: anyBusy,
          placeholder: 'http://100.64.0.12:7878\nhttps://node.example.com',
          oninput: (e) => setDraft('endpoints', e.target.value),
        })),
      h('div', { class: 'opt-grid' },
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('鉴权 Token（可选，推荐用环境变量）', 'Auth Token (optional)')),
          h('input', {
            type: 'password',
            class: 'inp mono',
            name: 'machine-token',
            value: draft('mach:token', ''),
            disabled: anyBusy || clearTok,
            placeholder: hasTok
              ? L('已保存 Token（留空保持不变）', 'Token saved (leave blank to keep)')
              : L('输入 Peer web.token', 'Peer web.token'),
            oninput: (e) => setDraft('token', e.target.value),
          }),
          hasTok ? h('label', { class: 'row', style: 'font-size:11.5px;gap:6px;cursor:pointer' },
            h('input', {
              type: 'checkbox',
              checked: clearTok,
              onchange: (e) => {
                setDraft('clear_token', e.target.checked ? '1' : '0');
                APP.schedule();
              },
            }),
            span('muted', L('清除已保存的内联 Token', 'Clear stored inline token'))) : null),
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('Token 环境变量 (token_env)', 'Token Env Var (token_env)')),
          h('input', {
            type: 'text',
            class: 'inp mono',
            name: 'machine-token-env',
            value: draft('mach:token_env', ''),
            disabled: anyBusy,
            placeholder: 'STARFANE_PEER_TOKEN',
            oninput: (e) => setDraft('token_env', e.target.value),
          }))),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('SSH 隧道回退目标（可选 ssh_target）', 'Optional SSH Tunnel Target (ssh_target)')),
        h('input', {
          type: 'text',
          class: 'inp mono',
          value: draft('mach:ssh_target', ''),
          disabled: anyBusy,
          placeholder: L('可选：用于直连失败时自动建 SSH 隧道或跨机文件/迁移', 'Optional: SSH loopback tunnel & migration target'),
          oninput: (e) => setDraft('ssh_target', e.target.value),
        })));
  } else {
    const curProv = draft('mach:bridge_provider', 'custom') || 'custom';
    modeSpecificFields = h('div', { class: 'stack-sm' },
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('桥接预设 (bridge_provider)', 'Bridge Provider Preset')),
        h('div', { class: 'chips' }, ...BRIDGE_PRESETS.map((p) => h('button', {
          type: 'button',
          class: `chip${curProv === p.id ? ' on' : ''}`,
          disabled: anyBusy,
          onclick: () => {
            setDraft('bridge_provider', p.id);
            if (!draft('mach:exec_cmd', '').trim() || BRIDGE_PRESETS.some((bp) => bp.exec.join('\n') === draft('mach:exec_cmd', '').trim())) {
              setDraft('exec_cmd', p.exec.join('\n'));
            }
            mm._fillRev = (mm._fillRev || 0) + 1;
            APP.schedule();
          },
        }, p.label)))),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('远端命令执行模板 (exec_cmd，每行一个参数)', 'Exec Command Template (exec_cmd, 1 arg per line)')),
        h('textarea', {
          class: 'inp mono',
          rows: 4,
          name: 'machine-exec-cmd',
          value: draft('mach:exec_cmd', ''),
          disabled: anyBusy,
          placeholder: 'ssh\n-o\nProxyCommand=cloudflared access ssh --hostname %h\nuser@host\nsh\n-s',
          oninput: (e) => setDraft('exec_cmd', e.target.value),
        })));
  }

  // Collapsible Advanced Options
  const advPanel = mm.advancedOpen ? h('div', { class: 'machine-adv-panel stack-sm' },
    h('div', { class: 'opt-grid' },
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('连接超时 (秒)', 'Connect Timeout (secs)')),
        h('input', {
          type: 'number',
          min: 1,
          max: 60,
          class: 'inp mono',
          value: draft('mach:connect_timeout_secs', '5'),
          oninput: (e) => setDraft('connect_timeout_secs', e.target.value),
        })),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('空闲自动休眠 (分钟，留空继承全局)', 'Auto-Suspend Idle Mins (blank = inherit)')),
        h('input', {
          type: 'number',
          min: 0,
          max: 1440,
          class: 'inp mono',
          value: draft('mach:auto_suspend_idle_mins', ''),
          placeholder: L('留空继承 / 0 禁用', 'blank inherit / 0 off'),
          oninput: (e) => setDraft('auto_suspend_idle_mins', e.target.value),
        }))),
    kind !== 'peer' ? h('div', { class: 'opt-grid' },
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('远端 tmux 路径', 'Remote tmux binary')),
        h('input', {
          type: 'text',
          class: 'inp mono',
          value: draft('mach:tmux_bin', 'tmux'),
          oninput: (e) => setDraft('tmux_bin', e.target.value),
        })),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('SSH 额外参数 (空格分隔)', 'Extra SSH args (space-separated)')),
        h('input', {
          type: 'text',
          class: 'inp mono',
          value: draft('mach:ssh_args', ''),
          placeholder: '-p 2222 -J bastion',
          oninput: (e) => setDraft('ssh_args', e.target.value),
        }))) : null,
    h('div', { class: 'opt-grid' },
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('通知归属策略', 'Notification Ownership')),
        h('select', {
          class: 'inp',
          onchange: (e) => setDraft('notify_ownership', e.target.value),
        },
          h('option', { value: '', selected: !draft('mach:notify_ownership', '') }, L('自动（SSH/Bridge 由 Hub 接管，Peer 各自负责）', 'Auto (Hub for SSH/Bridge, NodeLocal for Peer)')),
          h('option', { value: 'hub', selected: draft('mach:notify_ownership', '') === 'hub' }, L('Hub 统一接管通知 (hub)', 'Hub Owned (hub)')),
          h('option', { value: 'node_local', selected: draft('mach:notify_ownership', '') === 'node_local' }, L('节点各自通知 (node_local)', 'Node Local (node_local)')))),
      h('div', { class: 'machine-adv-checks' },
        h('label', { class: 'row', style: 'font-size:12px;gap:6px;cursor:pointer' },
          h('input', { type: 'checkbox', checked: draft('mach:push_watch', '1') !== '0', onchange: (e) => setDraft('push_watch', e.target.checked ? '1' : '0') }),
          h('span', null, L('启用实时推送监听 (push_watch)', 'Real-time push watch'))),
        kind !== 'peer' ? h('label', { class: 'row', style: 'font-size:12px;gap:6px;cursor:pointer' },
          h('input', { type: 'checkbox', checked: draft('mach:zellij_enabled', '1') !== '0', onchange: (e) => setDraft('zellij_enabled', e.target.checked ? '1' : '0') }),
          h('span', null, L('同时探测远端 Zellij', 'Detect remote Zellij'))) : null,
        kind !== 'peer' ? h('label', { class: 'row', style: 'font-size:12px;gap:6px;cursor:pointer' },
          h('input', { type: 'checkbox', checked: draft('mach:auto_restore_on_reboot', '0') === '1', onchange: (e) => setDraft('auto_restore_on_reboot', e.target.checked ? '1' : '0') }),
          h('span', null, L('远端重启后自动恢复最新快照', 'Auto-restore latest snapshot on reboot'))) : null,
        kind !== 'peer' ? h('label', { class: 'row', style: 'font-size:12px;gap:6px;cursor:pointer' },
          h('input', { type: 'checkbox', checked: draft('mach:include_shell_panes', '0') === '1', onchange: (e) => setDraft('include_shell_panes', e.target.checked ? '1' : '0') }),
          h('span', null, L('包含普通 Shell 窗格', 'Include plain shell panes'))) : null))) : null;

  const handlePreflight = () => {
    const payload = collectMachinePayload(isEdit);
    if (isEdit) payload.id = mm.editHostId;
    preflightHostApi(payload);
  };

  const handleSubmit = () => {
    const payload = collectMachinePayload(isEdit);
    if (!isEdit && !payload.id) {
      mm.err = L('请填写机器 ID（如 gpu-box）。', 'Please enter a machine ID (e.g. gpu-box).');
      APP.schedule();
      return;
    }
    if (isEdit) updateHostApi(mm.editHostId, payload);
    else addHostApi(payload);
  };

  return h('div', { class: 'modal-shell machine-modal' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('div', { class: 'row', style: 'gap:8px;min-width:0' },
        h('h3', { class: 'trunc' }, isEdit
          ? L(`配置远程机器 · ${hostDisplayName(mm.editHostId)}`, `Configure Machine · ${hostDisplayName(mm.editHostId)}`)
          : L('添加远程机器', 'Add Remote Machine')),
        isEdit ? span('tag mono', mm.editHostId) : null),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeModal })),
    h('div', { class: 'modal-body stack' },
      // Mode tabs
      h('div', { class: 'machine-mode-tabs', role: 'tablist' }, ...modeTabs.map((t) => h('button', {
        type: 'button',
        role: 'tab',
        'aria-selected': String(kind === t.id),
        class: `machine-mode-tab${kind === t.id ? ' on' : ''}`,
        disabled: anyBusy,
        onclick: () => {
          mm.kind = t.id;
          mm.preflight = null;
          mm.err = '';
          APP.schedule();
        },
      }, h('span', { class: 'machine-mode-lbl' }, t.label), h('span', { class: 'machine-mode-sub' }, t.sub)))),

      sshCandidatesSection,

      // Core identity fields
      h('div', { class: 'opt-grid' },
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('机器 ID (不可修改)', 'Machine ID (immutable)')),
          idInp),
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('显示名称', 'Display Name')),
          nameInp)),

      modeSpecificFields,

      isEdit ? h('label', { class: 'machine-enable-row' },
        h('input', {
          type: 'checkbox',
          checked: draft('mach:enabled', '1') !== '0',
          disabled: anyBusy,
          onchange: (e) => {
            setDraft('enabled', e.target.checked ? '1' : '0');
            APP.schedule();
          },
        }),
        h('span', null, L('启用该远程机器（取消勾选将暂停同步并从侧栏隐藏）', 'Enable this remote machine (uncheck to pause sync & hide from sidebar)'))) : null,

      // Preflight & Advanced toggle strip
      h('div', { class: 'machine-tools-row' },
        btn(mm.preflightBusy ? L('正在探测环境...', 'Probing...') : L('测试连接与环境探测', 'Test Connection & Probe'), {
          cls: 'sm',
          disabled: anyBusy || mm.preflightBusy,
          onclick: handlePreflight,
        }),
        h('button', {
          type: 'button',
          class: 'btn sm ghost',
          onclick: () => { mm.advancedOpen = !mm.advancedOpen; APP.schedule(); },
        }, mm.advancedOpen ? L('高级选项 ▾', 'Advanced ▾') : L('高级选项 ▸', 'Advanced ▸'))),

      renderPreflightReportCard(mm.preflight),
      advPanel,
      mm.batchMsg ? h('div', { class: 'callout warn', style: 'font-size:12px' }, mm.batchMsg) : null,
      mm.err ? h('div', { class: 'callout err', style: 'font-size:12px' }, mm.err) : null),

    h('div', { class: 'modal-foot machine-modal-foot' },
      isEdit ? h('div', { class: 'row-nowrap', style: 'gap:6px;margin-right:auto' },
        mm.confirmDelete
          ? [
            btn(L('确认移除', 'Confirm Remove'), {
              cls: 'danger sm',
              disabled: anyBusy,
              busyKey: `machine:del:${mm.editHostId}`,
              onclick: () => deleteHostApi(mm.editHostId),
            }),
            btn(L('取消移除', 'Keep'), {
              cls: 'ghost sm',
              disabled: anyBusy,
              onclick: () => { mm.confirmDelete = false; APP.schedule(); },
            }),
          ]
          : btn(L('移除机器', 'Remove'), {
            cls: 'ghost sm machine-del-trigger',
            disabled: anyBusy,
            title: L('仅从本机 starfane.toml 移除配置，不影响远端运行中的会话', 'Removes from local starfane.toml only; remote sessions keep running'),
            onclick: () => { mm.confirmDelete = true; APP.schedule(); },
          })) : null,
      btn(L('取消', 'Cancel'), { cls: 'ghost', disabled: anyBusy, onclick: closeModal }),
      btn(isEdit ? L('保存并热生效', 'Save & Hot-Reload') : L('添加并连接', 'Add & Connect'), {
        cls: 'primary',
        disabled: anyBusy,
        busyKey: 'machine:save',
        onclick: handleSubmit,
      })));
}
