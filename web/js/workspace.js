// starfane web console — workspace view (host-grouped sidebar + rename, reading cursor history,
// chunked full-history terminal + Nerd Font glyph toggle, prompt outline rail)
import {
  AGENTS,
  AGENT_DISPLAY,
  LIVE_TAIL_LINES,
  AGENT_AUTO_TMUX_SESSION,
  NON_TMUX_GROUP,
  NON_TMUX_OPEN_KEY,
  OUTLINE_COLLAPSED_KEY,
  PASTE_CHAR_LIMIT,
  PASTE_LINE_LIMIT,
  PREVIEW_PAGE_STEP,
  PREVIEW_STEPS,
  STATE_PRIO,
  TRANSCRIPT_LIMIT,
  TRANSCRIPT_PAGE_STEP,
  parseLeadingSlashToken,
} from './constants.js';
import {
  $,
  agentTag,
  btn,
  buildTelemetryStrip,
  clock,
  ctxBar,
  ctxPctOf,
  ctxTone,
  deliveryText,
  emptyState,
  errText,
  errorBanner,
  field,
  fmtBytes,
  fmtMs,
  h,
  isFin,
  patchTelemetryStripEl,
  recoveryStatusRow,
  skeleton,
  span,
  statusInd,
  toast,
  tpsOf,
  ttftOf,
  ttftTone,
} from './dom.js';
import {
  act,
  api,
  loadAll,
  loadAllTranscript,
  loadEarlierPreview,
  loadEarlierTranscript,
  loadPreview,
  loadSessionOutput,
  loadSlashCommands,
  loadTranscript,
  prefetchSessionOutput,
  probeHostApi,
  pauseHostRetryApi,
  qs,
  recoveryCancelApi,
  recoveryContinueApi,
  resizePaneApi,
  resumeSessionApi,
  sendSessionKeyApi,
  sessionNeedsLiveTail,
  suspendSessionApi,
  syncStateSilent,
} from './api.js';
import {
  applySlashItem,
  attachFoldedPaste,
  autoGrow,
  closeSlashMenu,
  composerHeightBounds,
  quoteReplyToComposer,
  renderAttachBar,
  renderComposerModeHint,
  saveComposerSelection,
  syncComposerBackdropScroll,
  syncComposerSlashHighlight,
  syncSlashActive,
  updateSlashFromInput,
  uploadImageFiles,
  workspacePipelineComposer,
} from './composer.js';
import { renderMarkdown } from './markdown.js';
import { L, getLang } from './i18n.js';
import { closeFileSuggestMenu, handleFileSuggestKeydown, updateFileSuggestFromInput } from './file_suggest.js';
import {
  createSearchModeToggle,
  getSidebarSearchMode,
  initSessionSearchShortcuts,
  onSidebarSearchInput,
  onSidebarSearchKeydown,
  patchSidebarFullTextResults,
  syncNameModeCtaSlot,
  syncSearchModeUi,
} from './session_search.js';
import {
  canCloseSessionWindow,
  canResumeSession,
  canSuspendSession,
  openCloseSessionModal,
  openModelSwitchModal,
  windowGroupKeyOf,
} from './overlays.js';
import {
  APP,
  S,
  UI,
  addOptimisticTurn,
  agentDisplayName,
  base,
  bumpSessionsRev,
  canSwitchSessionModel,
  clearPendingRewindHandoff,
  connState,
  currentSession,
  customAgentSpec,
  draft,
  enc,
  fmtRtt,
  formatRetryCountdown,
  sessionAgentId,
  getSplitWindowKeys,
  groupDisplayName,
  hasOptimisticTurn,
  hasPendingRewindHandoff,
  hashMessage,
  hashStr,
  hostDisplayName,
  hostLatencyInfo,
  hostOf,
  hostStatusLabel,
  isAutoSpawnedSession,
  isRemoteHost,
  isSystemWakePrompt,
  modelEffortLabel,
  muxKindOf,
  normalizeTurnText,
  paneDisplayId,
  pickDefaultSession,
  pvKeyOf,
  pvModeOf,
  reconcileOptimisticTurns,
  removeOptimisticTurn,
  rootSessions,
  rttTone,
  saveCollapsedGroups,
  saveCollapsedHosts,
  setShowAllSuspended,
  sessionDisplayGrouping,
  sessionHoverFullTitle,
  sessionLabel,
  sessionModelDisplay,
  sessionUnreadAttentionKind,
  sessionWindowTitle,
  short,
  shortPaneId,
  sidebarSubMeta,
  sidebarWindowTitle,
  stateText,
  subagentDisplayName,
  subagentsOf,
  visibleSubagentsOf,
  syncsForSession,
  tmuxGroupOf,
  updateOptimisticTurnStatus,
  upsertSession,
  windowZoomFactor,
  workspaceHash,
} from './store.js';
import { hydrateMathInElement } from './math.js';
import {
  createRawTerminalView,
  cycleGlyphMode,
  detectNerdFontSupport,
  effectiveGlyphMode,
  estimateTerminalCols,
  formatTerminalText,
  isTuiMenuSelectionLine,
  measureTermCharWidth,
  parseTerminalTurns,
  patchRawTerminalView,
  renderChunkedTerminal,
  toggleTermWrap,
} from './terminal.js';
import {
  collectSessionLinkedDocs,
  docsStackIconSvg,
  externalArrowSvg,
  linkedDocIconSvg,
  linkedDocMeta,
  renderLinkedDocRow,
  shortDocTitle,
} from './linked_docs.js';
import { interactivePromptStateFor, isInteractivePromptSession, renderInteractivePromptBar } from './views.js';
import { buildGitDiffHeaderButton } from './git_diff.js';
import { buildPortsHeaderControl, maybeAutoProbeSessionPorts } from './ports_popover.js';
import {
  buildSessionLineagePills,
  buildTimelineLineageBanner,
  canRolloverSession,
  computeSessionLineageSig,
  resolveRolloverChainHead,
} from './rollover.js';

export { renderInteractivePromptBar, collectSessionLinkedDocs };

const TIMELINE_CHUNK_SIZE = 20;
const HOVER_PREFETCH_MS = 120;
const SIDEBAR_WIDTH_KEY = 'starfane_sidebar_width';
const SIDEBAR_DEFAULT_W = 300;
const SIDEBAR_TABLET_DEFAULT_W = 256;
const SIDEBAR_TABLET_MAX_W = 340;
const SIDEBAR_MIN_W = 220;
const SIDEBAR_MAX_W = 560;
const composerDeliveryIssues = new Map();
const docsRailExpanded = new Set();
let docsPopOpenSid = null;
let docsPopListenersBound = false;
const SVG_NS = 'http://www.w3.org/2000/svg';

function ensureDocsPopDismissListeners() {
  if (docsPopListenersBound || typeof document === 'undefined') return;
  docsPopListenersBound = true;
  document.addEventListener('pointerdown', (e) => {
    if (!docsPopOpenSid) return;
    if (e.target instanceof Element && e.target.closest('.docs-float-wrap')) return;
    docsPopOpenSid = null;
    const s = currentSession();
    const effMode = s?.agent === 'shell' ? 'raw' : UI.outputMode;
    if (UI.wsShell && s) syncOutlineRail(UI.wsShell, s, effMode);
  });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && docsPopOpenSid) {
      docsPopOpenSid = null;
      const s = currentSession();
      const effMode = s?.agent === 'shell' ? 'raw' : UI.outputMode;
      if (UI.wsShell && s) syncOutlineRail(UI.wsShell, s, effMode);
    }
  });
}

function currentViewportWidth() {
  return (typeof window !== 'undefined' && window.innerWidth) || 1440;
}

export function sidebarDefaultWidth(vw = currentViewportWidth()) {
  return vw > 960 && vw <= 1180 ? SIDEBAR_TABLET_DEFAULT_W : SIDEBAR_DEFAULT_W;
}

export function sidebarMaxWidth(vw = currentViewportWidth(), zoomFactor = windowZoomFactor()) {
  const z = Number.isFinite(zoomFactor) && zoomFactor > 0 ? zoomFactor : 1;
  const logicalVw = vw / z;
  if (vw > 960 && vw <= 1180) {
    return Math.max(SIDEBAR_MIN_W, Math.min(SIDEBAR_TABLET_MAX_W, Math.floor(logicalVw * 0.36)));
  }
  return Math.max(SIDEBAR_MIN_W, Math.min(SIDEBAR_MAX_W, Math.floor(logicalVw * 0.48)));
}

export function clampSidebarWidth(w, vw = currentViewportWidth(), zoomFactor = windowZoomFactor()) {
  const defW = sidebarDefaultWidth(vw);
  const maxW = sidebarMaxWidth(vw, zoomFactor);
  return Math.round(Math.min(maxW, Math.max(SIDEBAR_MIN_W, Number.isFinite(w) ? w : defW)));
}

let hoverPrefetchTimer = 0;
let hoverPrefetchSid = null;

function cancelHoverPrefetch(sid = null) {
  if (sid && hoverPrefetchSid !== sid) return;
  if (hoverPrefetchTimer) {
    clearTimeout(hoverPrefetchTimer);
    hoverPrefetchTimer = 0;
  }
  hoverPrefetchSid = null;
}

function scheduleHoverPrefetch(s, e) {
  if (e && e.pointerType === 'touch') return;
  if (!s || !s.session_id || s.state === 'ended') return;
  if (s.session_id === currentSession()?.session_id) return;
  const hid = hostOf(s);
  if (hid !== 'local' && S.hosts.get(hid)?.status === 'offline') return;
  cancelHoverPrefetch();
  hoverPrefetchSid = s.session_id;
  hoverPrefetchTimer = setTimeout(() => {
    hoverPrefetchTimer = 0;
    const targetSid = hoverPrefetchSid;
    hoverPrefetchSid = null;
    if (!targetSid) return;
    const latest = S.sessions.get(targetSid);
    if (latest) prefetchSessionOutput(latest);
  }, HOVER_PREFETCH_MS);
}

function prefetchTopMobileSessions(list) {
  const curId = currentSession()?.session_id;
  let picked = 0;
  for (let i = 0; i < list.length && picked < 2; i++) {
    const s = list[i];
    if (!s || s.session_id === curId || s.state === 'ended') continue;
    const hid = hostOf(s);
    if (hid !== 'local' && S.hosts.get(hid)?.status === 'offline') continue;
    picked++;
    prefetchSessionOutput(s);
  }
}

function wsSvg(attrs, kids = []) {
  const el = document.createElementNS(SVG_NS, 'svg');
  for (const [k, v] of Object.entries(attrs)) {
    if (v != null) el.setAttribute(k, String(v));
  }
  for (const [tag, pattrs] of kids) {
    const child = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(pattrs)) {
      if (v != null) child.setAttribute(k, String(v));
    }
    el.appendChild(child);
  }
  return el;
}

function closeCrossIcon() {
  return wsSvg({
    class: 'ws-close-ico',
    viewBox: '0 0 16 16',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '2.1',
    'stroke-linecap': 'round',
    'aria-hidden': 'true',
  }, [
    ['path', { d: 'M4 4L12 12' }],
    ['path', { d: 'M12 4L4 12' }],
  ]);
}

function rewindHistoryIcon(size = 14) {
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: String(size),
    height: String(size),
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    ['path', { d: 'M3.5 9.5a6.5 6.5 0 1 1 1.9 4.6' }],
    ['polyline', { points: '3.5 5 3.5 9.5 8 9.5' }],
    ['polyline', { points: '10 6.8 10 10.2 12.6 11.6' }],
  ]);
}

function buildRewindHeaderButton(s) {
  if (!s || s.is_subagent || s.agent === 'shell') return null;
  const sid = s.session_id;
  return h('button', {
    type: 'button',
    class: 'btn sm ws-rewind-btn',
    'data-action': 'rewind',
    'data-sid': sid,
    'aria-label': L('打开时空回溯 (/rewind)', 'Open Rewind Timeline (/rewind)'),
    title: L('时空回溯 /rewind：按轮次预览改动、回滚工作区代码或回退对话上下文', 'Rewind (/rewind): preview changes per turn, restore code or rewind conversation'),
    onclick: () => APP.openRewindModal(sid),
  },
  rewindHistoryIcon(14),
  span('ws-lbl-desk', L('回溯', 'Rewind')));
}

function focusModeIcon(active, size = 14) {
  const paths = active
    ? [
      ['path', { d: 'M7.5 3.5v4h-4' }],
      ['path', { d: 'M12.5 3.5v4h4' }],
      ['path', { d: 'M7.5 16.5v-4h-4' }],
      ['path', { d: 'M12.5 16.5v-4h4' }],
    ]
    : [
      ['path', { d: 'M3.5 7.5V3.5h4' }],
      ['path', { d: 'M16.5 7.5V3.5h-4' }],
      ['path', { d: 'M3.5 12.5v4h4' }],
      ['path', { d: 'M16.5 12.5v4h-4' }],
    ];
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: String(size),
    height: String(size),
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, paths);
}

function openNewTabIcon(size = 13) {
  return wsSvg({
    class: 'ws-newtab-ico',
    viewBox: '0 0 16 16',
    width: String(size),
    height: String(size),
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.7',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    ['path', { d: 'M9.5 2.5h4v4' }],
    ['path', { d: 'M7 9l6.5-6.5' }],
    ['path', { d: 'M13.5 9.5v2.5a1.5 1.5 0 0 1-1.5 1.5H4A1.5 1.5 0 0 1 2.5 12V4A1.5 1.5 0 0 1 4 2.5h2.5' }],
  ]);
}

function inspectorPanelIcon(size = 14) {
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: String(size),
    height: String(size),
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    ['rect', { x: 2.5, y: 3.5, width: 15, height: 13, rx: 2 }],
    ['line', { x1: 12, y1: 3.5, x2: 12, y2: 16.5 }],
  ]);
}

function suspendMoonIcon(size = 14) {
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: String(size),
    height: String(size),
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    ['path', { d: 'M15.8 11.9A6.5 6.5 0 0 1 8.1 4.2a6.5 6.5 0 1 0 7.7 7.7Z' }],
  ]);
}

function buildFocusModeHeaderButton() {
  const active = Boolean(UI.focusMode);
  return h('button', {
    type: 'button',
    class: `btn sm ws-focus-btn${active ? ' on' : ''}`,
    'data-action': 'focus-mode',
    'aria-pressed': active ? 'true' : 'false',
    'aria-label': active ? L('退出专注模式 (快捷键 f)', 'Exit focus mode (shortcut f)') : L('进入专注模式 (快捷键 f)', 'Enter focus mode (shortcut f)'),
    title: active
      ? L('退出专注模式，恢复顶栏与会话列表（快捷键 f）', 'Exit focus mode and restore topbar & sessions sidebar (shortcut f)')
      : L('专注模式：仅在当前标签页隐藏顶栏与左侧会话栏，专注于本会话（快捷键 f）', 'Focus mode: hide topbar & sidebar in this browser tab only (shortcut f)'),
    onclick: () => APP.toggleFocusMode(),
  },
  focusModeIcon(active, 14),
  active
    ? [span('ws-focus-exit-desk', L('退出专注', 'Exit Focus')), span('ws-focus-exit-mob', L('退出', 'Exit'))]
    : span('ws-lbl-desk', L('专注', 'Focus')));
}

function buildFocusConnPill() {
  if (!UI.focusMode) return null;
  const cs = connState();
  if (cs === 'live') return null;
  const down = cs === 'down';
  const restarting = S.restarting;
  const txt = restarting
    ? L('重启中', 'Restarting')
    : (down ? L('连接断开', 'Offline') : L('重连中', 'Connecting'));
  return h('button', {
    type: 'button',
    class: `ws-focus-conn-pill${down ? ' is-down' : ''}`,
    title: L('与守护进程实时连接已中断，点击立即重连', 'Live daemon connection interrupted — click to reconnect'),
    onclick: () => { APP.connectSSE(); APP.loadAll(); },
  }, h('i', { class: `dot dot-${restarting ? 'restarting' : cs}` }), span(null, txt));
}

function menuDrawerIcon() {
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: '18',
    height: '18',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'aria-hidden': 'true',
  }, [
    ['line', { x1: 3, y1: 5.5, x2: 17, y2: 5.5 }],
    ['line', { x1: 3, y1: 10, x2: 17, y2: 10 }],
    ['line', { x1: 3, y1: 14.5, x2: 13, y2: 14.5 }],
  ]);
}

function outlineListIcon() {
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: '15',
    height: '15',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'aria-hidden': 'true',
  }, [
    ['line', { x1: 7, y1: 5.5, x2: 17, y2: 5.5 }],
    ['line', { x1: 7, y1: 10, x2: 17, y2: 10 }],
    ['line', { x1: 7, y1: 14.5, x2: 14.5, y2: 14.5 }],
    ['circle', { cx: 3.75, cy: 5.5, r: 0.9, fill: 'currentColor', stroke: 'none' }],
    ['circle', { cx: 3.75, cy: 10, r: 0.9, fill: 'currentColor', stroke: 'none' }],
    ['circle', { cx: 3.75, cy: 14.5, r: 0.9, fill: 'currentColor', stroke: 'none' }],
  ]);
}

function modeSwitchIcon(toRaw) {
  if (toRaw) {
    return wsSvg({
      class: 'ws-head-ico',
      viewBox: '0 0 20 20',
      width: '14',
      height: '14',
      fill: 'none',
      stroke: 'currentColor',
      'stroke-width': '1.85',
      'stroke-linecap': 'round',
      'stroke-linejoin': 'round',
      'aria-hidden': 'true',
    }, [
      ['rect', { x: 2.5, y: 3.5, width: 15, height: 13, rx: 2.5 }],
      ['path', { d: 'M6.5 8L9.2 10.2L6.5 12.4' }],
      ['line', { x1: 10.8, y1: 12.4, x2: 13.8, y2: 12.4 }],
    ]);
  }
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: '14',
    height: '14',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    ['rect', { x: 3.5, y: 3, width: 13, height: 14, rx: 2 }],
    ['line', { x1: 6.5, y1: 7.2, x2: 13.5, y2: 7.2 }],
    ['line', { x1: 6.5, y1: 10.2, x2: 13.5, y2: 10.2 }],
    ['line', { x1: 6.5, y1: 13.2, x2: 11, y2: 13.2 }],
  ]);
}

function infoDotsIcon() {
  return wsSvg({
    class: 'ws-head-ico',
    viewBox: '0 0 20 20',
    width: '16',
    height: '16',
    fill: 'currentColor',
    stroke: 'none',
    'aria-hidden': 'true',
  }, [
    ['circle', { cx: 4.5, cy: 10, r: 1.5 }],
    ['circle', { cx: 10, cy: 10, r: 1.5 }],
    ['circle', { cx: 15.5, cy: 10, r: 1.5 }],
  ]);
}

function hostBackupIcon() {
  return wsSvg({
    class: 'ws-host-backup-ico',
    viewBox: '0 0 16 16',
    width: '13',
    height: '13',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.6',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    ['path', { d: 'M3.2 5.4A5.5 5.5 0 1 1 2.7 9.5' }],
    ['path', { d: 'M2.4 3.1v2.6h2.6' }],
    ['path', { d: 'M8 5.2V8l2 1.2' }],
  ]);
}

function plusIcon() {
  return wsSvg({
    class: 'comp-mob-ico',
    viewBox: '0 0 20 20',
    width: '16',
    height: '16',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '2',
    'stroke-linecap': 'round',
    'aria-hidden': 'true',
  }, [
    ['line', { x1: 10, y1: 4.5, x2: 10, y2: 15.5 }],
    ['line', { x1: 4.5, y1: 10, x2: 15.5, y2: 10 }],
  ]);
}

function sendArrowIcon() {
  return wsSvg({
    class: 'comp-mob-ico',
    viewBox: '0 0 20 20',
    width: '16',
    height: '16',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '2.1',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    ['line', { x1: 10, y1: 15, x2: 10, y2: 5 }],
    ['path', { d: 'M5.5 9.5L10 5l4.5 4.5' }],
  ]);
}

function patchMobCtxEl(el, s) {
  if (!el) return el;
  const sid = s?.session_id || '';
  if (el.dataset.mobTelSid !== sid) el.dataset.mobTelSid = sid;
  const pctVal = ctxPctOf(s?.metrics);
  if (pctVal == null) {
    if (el.className !== 'ws-mob-ctx ws-hidden') el.className = 'ws-mob-ctx ws-hidden';
    if (el.textContent !== '') el.textContent = '';
    return el;
  }
  const tone = ctxTone(pctVal);
  const toneCls = tone === 'high' ? ' ws-tel-high' : tone === 'warn' ? ' ws-tel-warn' : '';
  const wantCls = `ws-mob-ctx${toneCls}`;
  const wantTxt = `CTX ${Math.round(pctVal)}%`;
  if (el.className !== wantCls) el.className = wantCls;
  if (el.textContent !== wantTxt) el.textContent = wantTxt;
  return el;
}

function buildMobCtxEl(s) {
  return patchMobCtxEl(h('span', { class: 'ws-mob-ctx ws-hidden', 'data-mob-tel-sid': s?.session_id || '' }), s);
}

function describeDeliveryIssue(r) {
  if (!r || typeof r !== 'object') {
    return L('服务端未返回投递结果', 'Server did not return a delivery report');
  }
  const rawDetail = String(r.gate?.detail || '').trim();
  const detailLow = rawDetail.toLowerCase();
  const failedChecks = Array.isArray(r.gate?.checks)
    ? r.gate.checks.filter((pair) => Array.isArray(pair) && pair[1] === false).map((pair) => pair[0])
    : [];
  const ack = String(r.ack || '');

  if (ack === 'stuck_in_prompt' || detailLow.includes('stuck in terminal input box')) {
    return L(
      '文本可能仍停留在终端输入框未提交，请点击「查看终端」核对或点击「重试发送」',
      'Message may still be sitting unsubmitted in the terminal input box — inspect terminal or click Retry',
    );
  }
  if (ack === 'copy_mode_race' || detailLow.includes('entered copy-mode during injection')) {
    return L(
      '发送瞬间终端进入了 tmux 复制/滚动模式，点击「重试发送」将自动退出并重新注入',
      'Pane entered tmux copy-mode during injection — click Retry to auto-exit copy-mode and resend',
    );
  }
  if (detailLow.includes('copy-mode') || failedChecks.includes('not_in_mode')) {
    return L(
      '终端 pane 正处于 tmux 交互模式/复制模式，无法直接写入；请退出该模式后重试',
      'Terminal pane is in a tmux interactive/copy mode and cannot accept input; exit that mode and retry',
    );
  }
  if (detailLow.includes('synchronize-panes') || failedChecks.includes('not_synchronized')) {
    return L(
      '该 tmux 窗口已开启 synchronize-panes（同步输入），为避免误发到其他 pane 已拦截',
      'This tmux window has synchronize-panes enabled — blocked to avoid broadcasting to other panes',
    );
  }
  if (
    detailLow.includes('pane is dead')
    || detailLow.includes('exited during injection')
    || detailLow.includes('disappeared during injection')
    || detailLow.includes('not found')
    || failedChecks.includes('pane_alive')
  ) {
    return L(
      `目标终端 pane 已退出或不可用${rawDetail ? `（${rawDetail}）` : ''}`,
      `Target terminal pane has exited or is unavailable${rawDetail ? ` (${rawDetail})` : ''}`,
    );
  }
  if (r.status === 'queued') {
    return L(
      `消息仅暂存到收件箱，未能直接注入终端${rawDetail ? `（${rawDetail}）` : ''}`,
      `Message was queued in inbox only and not injected into the terminal${rawDetail ? ` (${rawDetail})` : ''}`,
    );
  }
  if (rawDetail) return rawDetail;
  return deliveryText(r);
}

export function updateOutputClock(sessionId) {
  if (UI.view !== 'workspace' || currentSession()?.session_id !== sessionId) return;
  const el = $('.term-updated');
  if (el) el.textContent = L(`更新于 ${clock(Date.now())}`, `Updated ${clock(Date.now())}`);
}

function telemetrySigOf(s) {
  const m = s?.metrics;
  const dbMb = s?.agent === 'agy' && !s?.custom_agent ? Math.floor((S.agyDbSizes?.get(s?.session_id) || 0) / 1048576) : 0;
  const dbBusy = UI.busy.has(`compact-db:${s?.session_id || ''}`) ? 1 : 0;
  const dbArmed = S.autoCompactAgyOnIdle?.has?.(s?.session_id) ? 1 : 0;
  if (!m) return `${s?.session_id || ''}:none:${dbMb}:${dbBusy}:${dbArmed}:${getLang()}`;
  const turnCnt = m.recent_turn_count ?? m.recent_turns?.length ?? 0;
  return `${s.session_id}:${m.source || ''}:${m.context_used_pct ?? ''}:${m.context_used_tokens ?? ''}:${m.context_window_tokens ?? ''}:${m.tps ?? ''}:${m.ttft_ms ?? ''}:${m.avg_ttft_ms ?? ''}:${turnCnt}:${m.recent_turns?.at(-1)?.ts_ms || 0}:${m.total_input_tokens ?? ''}:${m.total_output_tokens ?? ''}:${m.total_cache_read_tokens ?? ''}:${m.last_output_tokens ?? ''}:${m.last_duration_ms ?? ''}:${dbMb}:${dbBusy}:${dbArmed}:${getLang()}`;
}

export function patchTelemetryStrip(sessionId) {
  if (UI.view !== 'workspace' || currentSession()?.session_id !== sessionId) return;
  const s = S.sessions.get(sessionId);
  const W = UI.wsShell;
  const el = W?.headEl?.querySelector('.ws-telemetry') || $('.ws-telemetry');
  if (el && s && el.dataset.telSid === sessionId) {
    const nextTelSig = telemetrySigOf(s);
    if (W && W.telSig === nextTelSig) return;
    patchTelemetryStripEl(el, s);
    const mobCtx = W?.headEl?.querySelector('.ws-mob-ctx[data-mob-tel-sid]');
    if (mobCtx && mobCtx.dataset.mobTelSid === sessionId) patchMobCtxEl(mobCtx, s);
    if (W) W.telSig = nextTelSig;
  }
}

function setOutlineActive(rail, activeIdx) {
  if (!rail) return;
  const want = activeIdx != null ? String(activeIdx) : '';
  if (rail._activeIdx === want) return;
  // Read-All before Write-All to avoid forced synchronous layout thrashing.
  const prevEl = rail._activeIdx && rail._itemByIdx ? rail._itemByIdx.get(rail._activeIdx) : null;
  const nextEl = want && rail._itemByIdx ? rail._itemByIdx.get(want) : null;
  const listEl = nextEl ? nextEl.closest('.outline-list') : null;
  let nextScrollTop = null;
  if (nextEl && listEl && listEl.clientHeight > 0) {
    const z = windowZoomFactor();
    const curScrollTop = listEl.scrollTop;
    const listRect = listEl.getBoundingClientRect();
    const itemRect = nextEl.getBoundingClientRect();
    if (itemRect.top < listRect.top + 4 * z) {
      nextScrollTop = Math.max(0, curScrollTop + (itemRect.top - listRect.top) / z - 6);
    } else if (itemRect.bottom > listRect.bottom - 4 * z) {
      nextScrollTop = curScrollTop + (itemRect.bottom - listRect.bottom) / z + 6;
    }
  }
  if (prevEl) prevEl.classList.remove('active');
  if (nextEl) {
    nextEl.classList.add('active');
    if (nextScrollTop !== null && listEl) listEl.scrollTop = nextScrollTop;
  }
  rail._activeIdx = want;
}

let activeJump = null;
let jumpTokenSeq = 0;

function isJumpActive() {
  return Boolean(activeJump || Date.now() < UI.jumpLockUntil);
}

function cancelActiveJump({ clearLock = false } = {}) {
  const cur = activeJump;
  if (cur) {
    activeJump = null;
    cur.cleanup();
  }
  if (clearLock) UI.jumpLockUntil = 0;
}

/**
 * Pure read phase of outline scroll spy: checks outer `.timeline-chunk` bounding boxes via binary
 * search so off-screen `content-visibility: auto` chunks are NEVER de-virtualized on scroll.
 */
function computeOutlineSpyActiveIdx(vp) {
  if (!vp || Date.now() < UI.jumpLockUntil) return null;
  const rail = UI.wsShell?.rail;
  if (!rail || !rail.isConnected || !rail._itemByIdx?.size) return null;
  const vpRect = vp.getBoundingClientRect();
  const anchorY = vpRect.top + Math.min(160, vpRect.height * 0.35);
  const tv = vp._tv;
  if (tv?.chunkOrder?.length) {
    const order = tv.chunkOrder;
    let lo = 0;
    let hi = order.length - 1;
    let hit = -1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      const entry = tv.chunkMap.get(order[mid]);
      if (!entry) break;
      const top = entry.el.getBoundingClientRect().top;
      if (top <= anchorY) {
        hit = mid;
        lo = mid + 1;
      } else {
        hi = mid - 1;
      }
    }
    let activeIdx = null;
    if (hit >= 0) {
      const hitEntry = tv.chunkMap.get(order[hit]);
      if (hitEntry?.userTurns?.length) {
        const rect = hitEntry.el.getBoundingClientRect();
        if (rect.bottom <= anchorY) {
          activeIdx = hitEntry.userTurns[hitEntry.userTurns.length - 1].idx;
        } else {
          for (let i = 0; i < hitEntry.userTurns.length; i++) {
            const ut = hitEntry.userTurns[i];
            if (ut.el.getBoundingClientRect().top <= anchorY) activeIdx = ut.idx;
            else break;
          }
        }
      } else if (hitEntry?.userTurnIdxs?.length) {
        const rect = hitEntry.el.getBoundingClientRect();
        activeIdx = rect.bottom <= anchorY
          ? hitEntry.userTurnIdxs[hitEntry.userTurnIdxs.length - 1]
          : hitEntry.userTurnIdxs[0];
      }
      for (let c = hit - 1; activeIdx == null && c >= 0; c--) {
        const prevEntry = tv.chunkMap.get(order[c]);
        if (prevEntry?.userTurns?.length) {
          activeIdx = prevEntry.userTurns[prevEntry.userTurns.length - 1].idx;
        } else if (prevEntry?.userTurnIdxs?.length) {
          activeIdx = prevEntry.userTurnIdxs[prevEntry.userTurnIdxs.length - 1];
        }
      }
    }
    if (activeIdx == null) {
      for (let c = 0; c < order.length; c++) {
        const entry = tv.chunkMap.get(order[c]);
        if (entry?.userTurns?.length) {
          activeIdx = entry.userTurns[0].idx;
          break;
        }
        if (entry?.userTurnIdxs?.length) {
          activeIdx = entry.userTurnIdxs[0];
          break;
        }
      }
    }
    return activeIdx;
  }
  const items = [...rail.querySelectorAll('.outline-item[data-turn-idx]')];
  if (!items.length) return null;
  let activeIdx = items[0].dataset.turnIdx;
  for (const it of items) {
    const el = document.getElementById(`turn-u-${it.dataset.turnIdx}`);
    if (!el) continue;
    if (el.getBoundingClientRect().top <= anchorY) activeIdx = it.dataset.turnIdx;
  }
  return activeIdx;
}

export function syncOutlineSpy(vp) {
  const activeIdx = computeOutlineSpyActiveIdx(vp);
  if (activeIdx != null && UI.wsShell?.rail) setOutlineActive(UI.wsShell.rail, activeIdx);
}

export function syncScrollLatestBtn(vp) {
  if (!vp) return;
  const b = UI.wsShell?.latestBtn || $('.scroll-latest-btn');
  const dist = b ? (vp.scrollHeight - vp.scrollTop - vp.clientHeight) : 0;
  const nextActiveIdx = computeOutlineSpyActiveIdx(vp);
  if (b) b.classList.toggle('show', dist > 120);
  if (nextActiveIdx != null && UI.wsShell?.rail) setOutlineActive(UI.wsShell.rail, nextActiveIdx);
}

const termTurnsCache = new Map();

function parseTerminalTurnsCached(text, hash, agent) {
  if (!text || !String(text).trim()) return [];
  const key = `${agent || ''}:${hash || hashStr(text)}`;
  const hit = termTurnsCache.get(key);
  if (hit) return hit;
  const parsed = parseTerminalTurns(text, agent);
  if (termTurnsCache.size >= 16) {
    const oldest = termTurnsCache.keys().next().value;
    if (oldest !== undefined) termTurnsCache.delete(oldest);
  }
  termTurnsCache.set(key, parsed);
  return parsed;
}

const promptCache = new Map();

function collectUserPromptsCached(s) {
  if (!s || s.agent === 'shell') return { prompts: [], sig: 'empty' };
  const tr = S.transcripts.get(s.session_id);
  const useTr = tr?.state === 'ok' && tr.source === 'transcript' && (tr.messages.length > 0 || (tr.userPrompts?.length || 0) > 0);
  const pv = !useTr && s.pane ? S.previews.get(pvKeyOf(s.pane)) : null;
  const serverPromptsKey = useTr && Array.isArray(tr.userPrompts)
    ? `${tr.userPrompts.length}:${tr.userPrompts.at(-1)?.seq ?? -1}`
    : '';
  const cacheKey = useTr
    ? `tr:${s.session_id}:${tr.hash}:${serverPromptsKey}:${getLang()}`
    : `pv:${s.session_id}:${pv?.hash || ''}:${getLang()}`;
  const hit = promptCache.get(cacheKey);
  if (hit) return hit;

  const out = [];
  let uIdx = 0;
  const sigParts = [];
  if (useTr) {
    const startSeq = Number.isFinite(tr.startSeq) ? tr.startSeq : 0;
    if (Array.isArray(tr.userPrompts) && startSeq > 0) {
      for (let i = 0; i < tr.userPrompts.length; i++) {
        const p = tr.userPrompts[i];
        if (!p || !Number.isFinite(p.seq) || p.seq >= startSeq) continue;
        if (isSystemWakePrompt(p.text || '')) continue;
        uIdx++;
        const preview = String(p.text || '').replace(/\s+/g, ' ').trim();
        const txt = preview || L('（空消息）', '(empty message)');
        out.push({ idx: uIdx, seq: p.seq, text: txt, ts_ms: p.ts_ms || null });
        sigParts.push(`${uIdx}:${p.seq}:${p.ts_ms || 0}:${hashStr(txt)}`);
      }
    }
    const msgs = tr.messages || [];
    for (let i = 0; i < msgs.length; i++) {
      const m = msgs[i];
      if (m.role !== 'user' || isSystemWakePrompt(m)) continue;
      uIdx++;
      const seq = startSeq + i;
      const preview = String(m.text || '').replace(/\s+/g, ' ').trim();
      const txt = preview || L('（空消息）', '(empty message)');
      out.push({ idx: uIdx, seq, text: txt, ts_ms: m.ts_ms || null });
      sigParts.push(`${uIdx}:${seq}:${m.ts_ms || 0}:${hashStr(txt)}`);
    }
  } else if (pv?.text?.trim()) {
    const msgs = parseTerminalTurnsCached(pv.text, pv.hash, s.agent);
    for (let i = 0; i < msgs.length; i++) {
      const m = msgs[i];
      if (m.role !== 'user' || isSystemWakePrompt(m)) continue;
      uIdx++;
      const preview = String(m.text || '').replace(/\s+/g, ' ').trim();
      const txt = preview || L('（空消息）', '(empty message)');
      out.push({ idx: uIdx, seq: i, text: txt, ts_ms: m.ts_ms || null });
      sigParts.push(`${uIdx}:${m.ts_ms || 0}:${hashStr(txt)}`);
    }
  }
  const entry = { prompts: out, sig: `${out.length}:${hashStr(sigParts.join('|'))}` };
  if (promptCache.size >= 16) {
    const oldest = promptCache.keys().next().value;
    if (oldest !== undefined) promptCache.delete(oldest);
  }
  promptCache.set(cacheKey, entry);
  return entry;
}

export function collectUserPrompts(s) {
  return collectUserPromptsCached(s).prompts;
}

function scrollViewportToBottom(vp) {
  if (!vp || isJumpActive()) return;
  vp.scrollTop = vp.scrollHeight;
  requestAnimationFrame(() => {
    if (!vp.isConnected || isJumpActive()) return;
    vp.scrollTop = vp.scrollHeight;
    syncScrollLatestBtn(vp);
  });
}

/**
 * Extract only the trailing `maxLines` lines from raw terminal capture before running
 * ANSI-strip and Nerd Font glyph normalization, avoiding O(full scrollback) work on 3s ticks.
 */
function extractLiveTail(rawText, maxLines = LIVE_TAIL_LINES) {
  if (!rawText) return '';
  const s = String(rawText);
  let end = s.length;
  while (end > 0 && (s.charCodeAt(end - 1) === 10 || s.charCodeAt(end - 1) === 13 || s.charCodeAt(end - 1) === 32)) {
    end--;
  }
  if (end === 0) return '';
  let idx = end;
  let nlCount = 0;
  const scanLines = maxLines + 8;
  while (idx > 0 && nlCount < scanLines) {
    const found = s.lastIndexOf('\n', idx - 1);
    if (found < 0) { idx = 0; break; }
    nlCount++;
    idx = found;
  }
  const slice = s.slice(idx > 0 ? idx + 1 : 0, end);
  const formatted = formatTerminalText(slice).trim();
  if (!formatted) return '';
  const lines = formatted
    .split('\n')
    .map((line) => (/^[\s─━═\-_]{24,}$/.test(line) ? '─'.repeat(28) : line));
  return lines.length > maxLines ? lines.slice(-maxLines).join('\n') : lines.join('\n');
}

function renderFloatDocPill(doc) {
  const meta = linkedDocMeta(doc);
  const shortTitle = shortDocTitle(doc, 18);
  const tooltip = [doc?.title || meta.label, meta.label, doc?.url].filter(Boolean).join('\n');
  return h('a', {
    class: 'docs-float-pill',
    href: doc.url,
    target: '_blank',
    rel: 'noopener noreferrer',
    title: tooltip,
  },
  h('span', { class: `linked-doc-ico sm ${meta.cls}` }, linkedDocIconSvg(doc.kind, 12)),
  h('span', { class: 'docs-float-title trunc' }, shortTitle),
  span('linked-doc-ext', externalArrowSvg(11)));
}

function syncOutlineRail(W, s, effectiveMode) {
  if (!W || !s) return;
  const isShell = s.agent === 'shell';
  const cached = isShell ? { prompts: [], sig: 'empty' } : collectUserPromptsCached(s);
  const prompts = cached.prompts;
  const docsCached = isShell ? { docs: [], sig: '' } : collectSessionLinkedDocs(s);
  const linkedDocs = docsCached.docs;

  const mobDocsBtn = W.mobDocsBtn || W.headEl?.querySelector('.ws-docs-mob-btn');
  if (mobDocsBtn) {
    const showMobDocs = linkedDocs.length > 0;
    mobDocsBtn.classList.toggle('ws-hidden', !showMobDocs);
    if (showMobDocs) {
      const cntStr = String(linkedDocs.length);
      if (mobDocsBtn.dataset.cnt !== cntStr) {
        mobDocsBtn.dataset.cnt = cntStr;
        const cntEl = mobDocsBtn.querySelector('.ws-docs-cnt');
        if (cntEl) cntEl.textContent = cntStr;
      }
      const lbl = L(`查看关联文档（${linkedDocs.length}）`, `Open linked docs (${linkedDocs.length})`);
      mobDocsBtn.setAttribute('aria-label', lbl);
      mobDocsBtn.title = lbl;
    }
  }

  const showMobToc = effectiveMode === 'reading' && prompts.length > 0;
  const mobBtn = W.mobOutlineBtn || W.headEl?.querySelector('.ws-outline-mob-btn');
  if (mobBtn) {
    mobBtn.classList.toggle('ws-hidden', !showMobToc);
    if (showMobToc) {
      const cntStr = String(prompts.length);
      if (mobBtn.dataset.cnt !== cntStr) {
        mobBtn.dataset.cnt = cntStr;
        const cntEl = mobBtn.querySelector('.ws-outline-cnt');
        if (cntEl) cntEl.textContent = cntStr;
      }
      const lbl = L(`打开提问目录（${prompts.length} 条）`, `Open prompt outline (${prompts.length})`);
      mobBtn.setAttribute('aria-label', lbl);
      mobBtn.title = lbl;
    }
  }

  const lang = getLang();
  const railExpanded = docsRailExpanded.has(s.session_id) ? 1 : 0;
  const showRail = effectiveMode === 'reading' && prompts.length > 0 && !UI.outlineCollapsed;
  const showReopen = effectiveMode === 'reading' && prompts.length > 0 && UI.outlineCollapsed;
  W.reopenBtn.classList.toggle('ws-hidden', !showReopen);
  if (showReopen) {
    W.reopenBtn.dataset.cnt = String(prompts.length);
    W.reopenBtn.textContent = L(`« 目录 (${prompts.length})`, `« Outline (${prompts.length})`);
  }
  const railSig = showRail
    ? `${s.session_id}|${effectiveMode}|${lang}|${cached.sig}|d:${docsCached.sig}|rx:${railExpanded}`
    : '';
  if (!showRail) {
    if (W.rail) { W.rail.remove(); W.rail = null; }
    W.railSig = '';
  } else if (W.railSig !== railSig || !W.rail?.isConnected) {
    W.railSig = railSig;
    if (!W.rail) W.rail = createOutlineRailShell();
    patchOutlineRail(W.rail, s, prompts, linkedDocs, docsCached.sig, cached.sig, railExpanded, lang);
    if (W.rail.parentNode !== W.bodySplit) W.bodySplit.appendChild(W.rail);
  }

  const railOpen = effectiveMode === 'reading' && prompts.length > 0 && !UI.outlineCollapsed;
  const showFloatDocs = effectiveMode === 'reading' && linkedDocs.length > 0 && !railOpen;
  if (!showFloatDocs && docsPopOpenSid === s.session_id) {
    docsPopOpenSid = null;
  }
  const popOpen = showFloatDocs && docsPopOpenSid === s.session_id;
  const floatSig = showFloatDocs ? `${s.session_id}|${docsCached.sig}|${popOpen ? 1 : 0}|${getLang()}` : '';
  if (W.floatSig !== floatSig && W.docsFloatSlot) {
    W.floatSig = floatSig;
    W.docsFloatSlot.classList.toggle('ws-hidden', !showFloatDocs);
    if (!showFloatDocs) {
      W.docsFloatSlot.replaceChildren();
    } else if (linkedDocs.length <= 2) {
      W.docsFloatSlot.replaceChildren(...linkedDocs.map((d) => renderFloatDocPill(d)));
    } else {
      const triggerBtn = h('button', {
        type: 'button',
        class: `docs-float-pill is-trigger${popOpen ? ' on' : ''}`,
        'aria-expanded': popOpen ? 'true' : 'false',
        title: L(`查看全部 ${linkedDocs.length} 个关联文档`, `Show all ${linkedDocs.length} linked docs`),
        onclick: (e) => {
          e.stopPropagation();
          ensureDocsPopDismissListeners();
          docsPopOpenSid = (docsPopOpenSid === s.session_id) ? null : s.session_id;
          const curMode = s.agent === 'shell' ? 'raw' : UI.outputMode;
          syncOutlineRail(W, s, curMode);
        },
      }, docsStackIconSvg(13), span(null, L(`文档 · ${linkedDocs.length}`, `Docs · ${linkedDocs.length}`)), span('docs-caret', popOpen ? '▴' : '▾'));
      const pop = popOpen
        ? h('div', { class: 'docs-float-pop', role: 'dialog', 'aria-label': L('本对话关联文档', 'Conversation Linked Docs') },
          h('div', { class: 'docs-float-pop-head' },
            span('docs-float-pop-title', L(`关联文档 · ${linkedDocs.length}`, `Linked Docs · ${linkedDocs.length}`))),
          h('div', { class: 'docs-float-pop-list' }, ...linkedDocs.map((d) => renderLinkedDocRow(d, { variant: 'pop' }))))
        : null;
      W.docsFloatSlot.replaceChildren(...[renderFloatDocPill(linkedDocs[0]), triggerBtn, pop].filter(Boolean));
    }
  }
  const showReopenNow = !W.reopenBtn.classList.contains('ws-hidden');
  if (W.cornerDock) W.cornerDock.classList.toggle('ws-hidden', !showReopenNow && !showFloatDocs);
}

function syncInteractivePromptBar(W, s) {
  if (!W?.promptBarSlot) return;
  const pState = interactivePromptStateFor(s);
  if (!pState.show) {
    if (W.promptBarSig || !W.promptBarSlot.classList.contains('ws-hidden')) {
      W.promptBarSig = '';
      W.promptBarSlot.classList.add('ws-hidden');
      W.promptBarSlot.replaceChildren();
    }
    return;
  }
  const sid = s.session_id;
  const writeInOpen = Boolean(UI.promptWriteIn.get(sid)?.open);
  const busySig = [...UI.busy]
    .filter((k) => k === `key:${sid}` || k.startsWith(`key:${sid}:`))
    .sort()
    .join(',');
  const sig = `${sid}|${s.state}|${s.pane || ''}|${hashStr(s.last_error || '')}|${pState.pvSrc.hash}|${busySig}|w:${writeInOpen ? 1 : 0}|${UI.termGlyphMode}:${effectiveGlyphMode()}|${getLang()}`;
  if (W.promptBarSig === sig && !W.promptBarSlot.classList.contains('ws-hidden')) return;

  const prevDetails = W.promptBarSlot.querySelector('.prompt-raw-details');
  const prevDetailsOpen = Boolean(prevDetails?.open);
  const prevInput = W.promptBarSlot.querySelector('.prompt-writein-input');
  const hadInputFocus = Boolean(prevInput && document.activeElement === prevInput);
  const selStart = hadInputFocus ? prevInput.selectionStart : null;
  const selEnd = hadInputFocus ? prevInput.selectionEnd : null;

  W.promptBarSig = sig;
  const node = renderInteractivePromptBar(s, { variant: 'workspace', autoFetchPreview: true });
  if (node) {
    W.promptBarSlot.classList.remove('ws-hidden');
    W.promptBarSlot.replaceChildren(node);
    if (prevDetailsOpen) {
      const nextDetails = W.promptBarSlot.querySelector('.prompt-raw-details');
      if (nextDetails) nextDetails.open = true;
    }
    if (hadInputFocus) {
      const nextInput = W.promptBarSlot.querySelector('.prompt-writein-input');
      if (nextInput) {
        nextInput.focus();
        if (selStart != null && selEnd != null && typeof nextInput.setSelectionRange === 'function') {
          try { nextInput.setSelectionRange(selStart, selEnd); } catch { /* ignore non-text selection error */ }
        }
      }
    }
  } else {
    W.promptBarSlot.classList.add('ws-hidden');
    W.promptBarSlot.replaceChildren();
  }
}

export function notifyOutputUpdated(sessionId) {
  if (UI.view !== 'workspace' || currentSession()?.session_id !== sessionId) { APP.schedulePassive(); return; }
  const W = UI.wsShell;
  const vp = W?.vp || $('.term-viewport');
  const s = currentSession();
  const effMode = s?.agent === 'shell' ? 'raw' : UI.outputMode;
  if (!vp || !s || vp.dataset.sid !== s.session_id || vp.dataset.mode !== effMode) {
    APP.schedule();
    return;
  }
  syncOutputViewport(vp, s);
  updateOutputClock(sessionId);
  if (W) {
    syncOutlineRail(W, s, effMode);
    syncInteractivePromptBar(W, s);
  }
}

export function ackSessionError(s) {
  if (!s) return;
  return act(`ack:${s.session_id}`, async () => {
    const updated = await api('POST', `/api/sessions/${enc(s.session_id)}/ack`, {});
    if (updated?.session_id) upsertSession(updated);
    syncStateSilent();
    return updated;
  }, L('已清除异常状态', 'Error state cleared'));
}

function recoverySigOf(s) {
  const r = s?.recovery;
  const rStr = r ? `${r.status || ''}:${r.attempt || 0}:${r.max_retries || 0}:${r.next_retry_ms || 0}:${hashStr(r.detail || '')}` : '';
  return `${rStr}:${UI.busy.has(`rec-cont:${s?.session_id}`) ? 1 : 0}:${UI.busy.has(`rec-cancel:${s?.session_id}`) ? 1 : 0}`;
}

function sessionAlertBanner(s) {
  if (!s || (s.state !== 'error' && !s.last_error && !s.recovery)) return null;
  if (isInteractivePromptSession(s) || interactivePromptStateFor(s).parsed) return null;
  const detail = s.last_error || L('Agent 上报了错误状态，请查看下方终端实时行或事件记录。', 'Agent reported an error state — check the live terminal tail or recent events below.');
  const canContinue = s.agent !== 'shell' && Boolean(s.pane) && s.state !== 'ended';
  const recRow = recoveryStatusRow(s.recovery);
  return h('div', { class: 'callout err recovery-banner' },
    h('div', { class: 'stack-xs grow' },
      h('strong', null, L(`会话${stateText(s.state)}`, `Session: ${stateText(s.state)}`)),
      h('span', null, detail),
      recRow),
    h('div', { class: 'recovery-actions' },
      canContinue ? btn(L('▶ 立即继续', '▶ Continue'), {
        cls: 'primary sm',
        busyKey: `rec-cont:${s.session_id}`,
        onclick: () => recoveryContinueApi(s.session_id),
      }) : null,
      s.recovery?.status === 'scheduled' ? btn(L('取消自动重试', 'Cancel auto-retry'), {
        cls: 'sm',
        busyKey: `rec-cancel:${s.session_id}`,
        onclick: () => recoveryCancelApi(s.session_id),
      }) : null,
      btn(L('清除异常状态', 'Clear error state'), { cls: 'sm danger', busyKey: `ack:${s.session_id}`, onclick: () => ackSessionError(s) })));
}

function buildStaleBanner(s, staleErr, onRetry) {
  if (!staleErr) return null;
  const hid = hostOf(s);
  const remote = isRemoteHost(hid);
  const hRec = remote ? S.hosts.get(hid) : null;
  const hStatus = hRec?.status || 'online';
  const showReconnect = remote && (hStatus === 'degraded' || hStatus === 'offline');
  return h('div', { class: 'stale-banner', role: 'status' },
    h('span', { class: 'stale-banner-msg' },
      h('i', { class: `dot dot-${hStatus === 'offline' ? 'down' : 'degraded'}` }),
      h('span', null, L(
        `同步暂时受阻，正显示缓存内容：${staleErr}`,
        `Sync interrupted — showing cached output: ${staleErr}`,
      ))),
    h('span', { class: 'stale-banner-acts' },
      onRetry ? btn(L('重试', 'Retry'), { cls: 'xs', onclick: onRetry }) : null,
      showReconnect ? btn(L('重连主机', 'Reconnect'), {
        cls: 'xs',
        busyKey: `probe-host:${hid}`,
        onclick: () => probeHostApi(hid),
      }) : null));
}

function buildGlyphTogglePill() {
  const native = detectNerdFontSupport();
  const eff = effectiveGlyphMode();
  const label = native && UI.termGlyphMode === 'auto'
    ? 'Nerd Font ✓'
    : (eff === 'compat' ? L('图标: 兼容', 'Icons: Compat') : L('图标: 原始', 'Icons: Raw'));
  const cls = `glyph-pill${native && eff === 'raw' ? ' native' : eff === 'compat' ? ' on' : ''}`;
  const title = eff === 'compat'
    ? L('当前自动将 Nerd Font / Powerline 私有图标转为通用 Unicode（避免乱码方块）；点击切换原始字符', 'Translating Nerd Font / Powerline glyphs to standard Unicode to prevent missing glyph boxes; click to toggle raw glyphs')
    : (native ? L('已检测到本地 Nerd Font，正在原生渲染图标；点击可切到通用兼容图标', 'Local Nerd Font detected — rendering native glyphs; click to switch to compatible Unicode glyphs') : L('正在显示终端原始字符（若出现方块乱码，点击切回兼容图标模式）', 'Showing raw terminal glyphs (click to switch back to compatible mode if boxes appear)'));
  return h('button', { type: 'button', class: cls, title, onclick: cycleGlyphMode }, label);
}

const autoFitAttempted = new Map();

function computeFitTargetSize() {
  const vp = UI.wsShell?.vp || $('.term-viewport');
  const vpW = vp?.clientWidth || 0;
  const vpH = vp?.clientHeight || 0;
  if (vpW * windowZoomFactor() < 900) return null;
  const charW = measureTermCharWidth();
  const cols = Math.min(148, Math.max(116, Math.floor((vpW - 96) / charW)));
  const rows = Math.min(54, Math.max(32, Math.floor(((vpH || 720) - 160) / 21)));
  return { cols, rows };
}

function maybeAutoFitDetachedPane(pane, pv) {
  if (!pane || !pv || pv.state !== 'ok' || pv.canResize !== true || UI.termWrap) return;
  if (!(pv.paneWidth > 0 && pv.paneWidth <= 96)) return;
  const target = computeFitTargetSize();
  if (!target || target.cols <= pv.paneWidth + 8) return;
  if (autoFitAttempted.get(pane) === target.cols) return;
  autoFitAttempted.set(pane, target.cols);
  queueMicrotask(() => {
    resizePaneApi(pane, target.cols, target.rows, { silent: true }).catch(() => {});
  });
}

function buildWrapTogglePill() {
  const wrap = Boolean(UI.termWrap);
  return h('button', {
    type: 'button',
    class: `glyph-pill${wrap ? ' on' : ''}`,
    title: wrap
      ? L('当前按容器宽度自动折行；点击切换为保留原始终端列宽与横向滚动（分隔线与底栏不折断）', 'Soft-wrapping to viewport width; click to preserve exact terminal columns with horizontal scroll')
      : L('当前保留原始终端列宽（超出时横向滚动，分隔线与底栏不折断）；点击开启自动折行', 'Preserving exact terminal columns (horizontal scroll on overflow); click to enable soft-wrap'),
    onclick: toggleTermWrap,
  }, wrap ? L('自动换行: 开', 'Wrap: On') : L('不换行', 'No wrap'));
}

function buildRawToolbar(pane, curMode, actualLines, pv) {
  const key = pvKeyOf(pane, curMode);
  const isLoading = S.previews.get(key)?.state === 'loading';
  const totalLines = pv?.totalLines || actualLines;
  const dimLabel = pv?.paneWidth && pv?.paneHeight ? `${pv.paneWidth}×${pv.paneHeight}` : '';
  const statusText = curMode === 'all'
    ? L(`显示全部 ${actualLines} 行${pv?.truncated ? '（已达 4 MiB 安全上限）' : ''}`, `Showing all ${actualLines} lines${pv?.truncated ? ' (hit 4 MiB safety limit)' : ''}`)
    : (totalLines > actualLines ? L(`显示 ${actualLines} / 共 ${totalLines} 行`, `Showing ${actualLines} / ${totalLines} lines`) : L(`显示 ${actualLines} 行`, `Showing ${actualLines} lines`));
  return h('div', { class: 'raw-toolbar' },
    h('div', { class: 'row-nowrap', style: 'gap:8px;min-width:0' },
      span('muted tabular', statusText),
      dimLabel ? span('tag tabular', dimLabel) : null,
      pv?.staleErr ? span('tag soft-amber', L('缓存', 'Cached')) : null,
      pv?.paginated ? span('tag soft-blue', L('已暂停自动滚动', 'Auto-scroll paused')) : null),
    h('div', { class: 'row-nowrap', style: 'gap:6px;flex-wrap:wrap' },
      h('div', { class: 'view-seg' }, PREVIEW_STEPS.map((step) => h('button', {
        type: 'button',
        class: curMode === step ? 'on' : '',
        disabled: isLoading && curMode !== step,
        onclick: () => {
          UI.pvLines.set(pane, step);
          loadPreview(pane, { mode: step, silent: false });
          APP.schedule();
        },
      }, step === 'all' ? L('全部历史', 'All history') : L(`${step} 行`, `${step} lines`)))),
      pv?.canResize ? btn(L('适配宽屏', 'Fit width'), {
        cls: 'xs ghost',
        busyKey: `resize:${pane}`,
        title: L('将后台 tmux 窗格安全扩展到当前桌面宽度（仅在无本地客户端 attach 且单窗格时生效）', 'Resize detached single-pane tmux window to current desktop width'),
        onclick: () => {
          const target = computeFitTargetSize() || { cols: 140, rows: 40 };
          resizePaneApi(pane, target.cols, target.rows).then((res) => {
            if (res && !res.resized) {
              toast(L(`未调整 (${res.reason || '受保护'})`, `Unchanged (${res.reason || 'protected'})`), 'info');
            }
          }).catch(() => {});
        },
      }) : null,
      buildGlyphTogglePill(),
      buildWrapTogglePill(),
      btn(L('刷新', 'Refresh'), { cls: 'xs', onclick: () => loadPreview(pane, { mode: curMode, silent: false, force: true }) })));
}

function buildRawKeybar(s) {
  if (!s?.pane || s.state === 'ended' || s.state === 'suspended') return null;
  const sid = s.session_id;
  const busy = UI.busy.has(`key:${sid}`);
  const keys = [
    { key: 'Up', label: '↑', title: L('上移光标 (Up)', 'Move up (Up)') },
    { key: 'Down', label: '↓', title: L('下移光标 (Down)', 'Move down (Down)') },
    { key: 'Tab', label: 'Tab', title: L('切换焦点 / 补全 (Tab)', 'Tab') },
    { key: 'Space', label: 'Space', title: L('切换选项 (Space)', 'Space') },
    { key: 'Enter', label: L('↵ 确认', '↵ Enter'), cls: 'primary xs', title: L('发送回车确认当前选中项 (Enter)', 'Send Enter to confirm') },
    { key: 'Escape', label: 'Esc', title: L('取消 / 退出当前菜单 (Esc)', 'Cancel / Escape') },
    { key: 'C-c', label: 'Ctrl+C', title: L('中断当前输出 (Ctrl+C)', 'Interrupt (Ctrl+C)') },
  ];
  return h('div', { class: 'raw-keybar', role: 'toolbar', 'aria-label': L('终端交互快捷键', 'Terminal TUI keys') },
    span('muted raw-keybar-lbl', L('终端快捷键', 'TUI Keys')),
    h('div', { class: 'row-nowrap', style: 'gap:6px;flex-wrap:wrap' },
      ...keys.map((spec) => btn(spec.label, {
        cls: spec.cls || 'xs ghost',
        disabled: busy,
        title: spec.title,
        onclick: () => sendSessionKeyApi(sid, spec.key),
      }))));
}

function buildRawOlderBar(pane, pv) {
  if (!pv || pv.state !== 'ok' || !pv.hasMore || !(pv.nextBeforeLine > 0)) return null;
  const remaining = pv.nextBeforeLine;
  return h('div', { class: 'history-bar' },
    span('muted tabular', L(`上方还有 ${remaining} 行更早的终端滚动历史`, `${remaining} earlier scrollback lines above`)),
    h('div', { class: 'row-nowrap', style: 'gap:6px' },
      btn(L(`加载更早 (+${Math.min(PREVIEW_PAGE_STEP, remaining)} 行)`, `Load earlier (+${Math.min(PREVIEW_PAGE_STEP, remaining)} lines)`), {
        cls: 'xs',
        busyKey: `pvmore:${pane}`,
        onclick: () => loadEarlierPreview(pane, PREVIEW_PAGE_STEP),
      }),
      btn(L('加载全部历史', 'Load all history'), {
        cls: 'ghost xs',
        onclick: () => {
          UI.pvLines.set(pane, 'all');
          loadPreview(pane, { mode: 'all', silent: false });
          APP.schedule();
        },
      })));
}

function buildHistoryBar(s, tr) {
  if (!tr || tr.state !== 'ok' || tr.source !== 'transcript') return null;
  const msgs = Array.isArray(tr.messages) ? tr.messages : [];
  const wakeCount = msgs.filter(isSystemWakePrompt).length;
  const shown = msgs.length - (UI.showSystemWakes ? 0 : wakeCount);
  const total = tr.totalMessages || msgs.length;
  const wakeToggleBtn = wakeCount > 0
    ? btn(
      UI.showSystemWakes
        ? L(`隐藏系统唤醒 (${wakeCount})`, `Hide wakeups (${wakeCount})`)
        : L(`已隐藏 ${wakeCount} 条系统唤醒 · 显示`, `Hidden ${wakeCount} wakeups · Show`),
      {
        cls: 'ghost xs',
        onclick: () => {
          UI.showSystemWakes = !UI.showSystemWakes;
          APP.rerender();
        },
      },
    )
    : null;
  const pausedTag = tr.autoPollPaused
    ? span('tag soft-blue', L('自动刷新已暂停', 'Auto-refresh paused'))
    : null;
  const refreshLatestBtn = tr.autoPollPaused
    ? btn(L('刷新最新', 'Refresh'), {
      cls: 'xs',
      onclick: () => loadTranscript(s.session_id, { silent: false, all: Boolean(tr.explicitAll) }),
    })
    : null;
  const compactBtn = (msgs.length > TRANSCRIPT_LIMIT)
    ? btn(L(`收起至最近 ${TRANSCRIPT_LIMIT} 条`, `Compact to latest ${TRANSCRIPT_LIMIT}`), {
      cls: 'ghost xs',
      onclick: () => APP.compactTranscript(s.session_id),
    })
    : null;
  if (tr.hasMore) {
    const earlier = tr.nextBefore ?? tr.startSeq ?? Math.max(0, total - msgs.length);
    return h('div', { class: 'history-bar' },
      h('div', { class: 'row-nowrap', style: 'gap:8px;flex-wrap:wrap' },
        span('muted tabular', L(`已显示最近 ${shown} / 共 ${total} 条对话（上方还有 ${earlier} 条）`, `Showing latest ${shown} / ${total} messages (${earlier} earlier above)`)),
        pausedTag),
      h('div', { class: 'row-nowrap', style: 'gap:6px;flex-wrap:wrap' },
        wakeToggleBtn,
        refreshLatestBtn,
        btn(L(`加载更早 (+${Math.min(TRANSCRIPT_PAGE_STEP, earlier)})`, `Load earlier (+${Math.min(TRANSCRIPT_PAGE_STEP, earlier)})`), {
          cls: 'xs',
          busyKey: `trmore:${s.session_id}`,
          onclick: () => loadEarlierTranscript(s.session_id, TRANSCRIPT_PAGE_STEP),
        }),
        btn(L(`加载全部 (${total})`, `Load all (${total})`), {
          cls: 'ghost xs',
          busyKey: `trall:${s.session_id}`,
          onclick: () => loadAllTranscript(s.session_id),
        }),
        compactBtn));
  }
  if (msgs.length > 120 || (tr.explicitAll && msgs.length > TRANSCRIPT_LIMIT) || tr.autoPollPaused || wakeCount > 0) {
    const summaryTxt = (msgs.length > 120 || (tr.explicitAll && msgs.length > TRANSCRIPT_LIMIT) || tr.autoPollPaused)
      ? L(`已加载全部 ${shown} 条对话`, `Showing all ${shown} messages`)
      : L('已开启纯净阅读（系统唤醒已隐藏）', 'Clean view (system wakeups hidden)');
    return h('div', { class: 'history-bar' },
      h('div', { class: 'row-nowrap', style: 'gap:8px;flex-wrap:wrap' },
        span('muted tabular', summaryTxt),
        pausedTag),
      h('div', { class: 'row-nowrap', style: 'gap:6px;flex-wrap:wrap' },
        wakeToggleBtn,
        refreshLatestBtn,
        compactBtn));
  }
  return null;
}

function parseSystemCardText(rawText) {
  const txt = String(rawText || '').trim();
  const nl = txt.indexOf('\n');
  const firstLine = (nl >= 0 ? txt.slice(0, nl) : txt).trim();
  const rest = (nl >= 0 ? txt.slice(nl + 1) : '').trim();
  let tag = L('系统消息', 'System');
  let customTag = false;
  let body = txt;
  let previewOverride = '';
  if (firstLine.startsWith('[后台任务') && firstLine.endsWith(']')) {
    const inner = firstLine.slice(1, -1);
    tag = L(inner, inner.replace(/^后台任务/, 'Background Task').replace(/：/g, ': '));
    customTag = true;
    body = rest || txt;
  } else if (firstLine === '[Swarm 通知]') {
    tag = L('Swarm 通知', 'Swarm Notice');
    customTag = true;
    body = rest || txt;
  } else if (/^\[starfane handoff H-[A-Z0-9_-]+\]$/i.test(firstLine)) {
    const fromMatch = /^from:\s*([^\s(|]+)/im.exec(rest);
    const fromAgent = fromMatch ? fromMatch[1].trim() : '';
    tag = fromAgent
      ? L(`Agent 交接 · ${fromAgent}`, `Handoff · ${fromAgent}`)
      : L('Agent 交接', 'Agent Handoff');
    customTag = true;
    const sumMatch = /^summary:\s*(.+)$/im.exec(rest);
    if (sumMatch && sumMatch[1].trim()) {
      previewOverride = sumMatch[1].trim();
    }
    body = txt;
  } else {
    const stagedMatch = /^starfane handoff (H-[A-Z0-9_-]+)\s+\(([^)\s]+)\s*->\s*([^)]+)\):\s*([\s\S]+)$/i.exec(txt);
    if (stagedMatch) {
      const fromAgent = stagedMatch[2].trim();
      tag = fromAgent
        ? L(`Agent 交接 · ${fromAgent}`, `Handoff · ${fromAgent}`)
        : L('Agent 交接', 'Agent Handoff');
      customTag = true;
      previewOverride = stagedMatch[4].replace(/\s+/g, ' ').trim();
      body = txt;
    } else {
      const m = /^\[来自 ([^\]]+) 消息\]$/.exec(firstLine);
      if (m) {
        tag = `Agent · ${m[1]}`;
        customTag = true;
        body = rest || txt;
      }
    }
  }
  const preview = previewOverride || body.replace(/\s+/g, ' ').trim();
  return { tag, customTag, preview, body };
}

const INTERMEDIATE_COLLAPSE_LINES = 6;
const INTERMEDIATE_COLLAPSE_CHARS = 280;
const LEGACY_MID_COLLAPSE_LINES = 8;
const LEGACY_MID_COLLAPSE_CHARS = 400;

const SWARM_FALLBACK_TOOLS = new Set(['swarm_wait', 'TeamCreate']);
const SUBAGENT_FALLBACK_TOOLS = new Set([
  'invoke_subagent',
  'run_workflow',
  'Agent',
  'Task',
  'SendMessage',
  'spawn_agent',
  'wait_agent',
  'resume_agent',
  'spawn_session',
  'create_handoff',
  'start_pipeline',
]);

function toolLeafName(name) {
  const raw = String(name || '').trim();
  if (!raw) return '';
  const afterDunder = raw.includes('__') ? raw.slice(raw.lastIndexOf('__') + 2) : raw;
  const afterDot = afterDunder.includes('.') ? afterDunder.slice(afterDunder.lastIndexOf('.') + 1) : afterDunder;
  return afterDot.includes(':') ? afterDot.slice(afterDot.lastIndexOf(':') + 1) : afterDot;
}

function delegationKindOf(msg) {
  if (!msg || msg.role !== 'assistant') return null;
  if (msg.delegation === 'swarm' || msg.delegation === 'subagent') return msg.delegation;
  if (!Array.isArray(msg.tools) || !msg.tools.length) return null;
  let foundSubagent = false;
  for (let i = 0; i < msg.tools.length; i++) {
    const leaf = toolLeafName(msg.tools[i]);
    if (!leaf) continue;
    if (SWARM_FALLBACK_TOOLS.has(leaf)) return 'swarm';
    if (SUBAGENT_FALLBACK_TOOLS.has(leaf)) foundSubagent = true;
  }
  return foundSubagent ? 'subagent' : null;
}

function buildDelegationPill(kind) {
  if (!kind) return null;
  const label = kind === 'swarm'
    ? L('Swarm 协作派发', 'Swarm Delegated')
    : L('子代理派发', 'Subagent Delegated');
  const title = kind === 'swarm'
    ? L('该回复已向 Swarm 协作组派发后台任务', 'This turn delegated background work to a Swarm worker')
    : L('该回复已派发子代理在后台执行任务', 'This turn delegated background work to a subagent');
  return h('span', { class: `msg-delegation-pill is-${kind}`, title },
    h('i', { class: 'msg-delegation-dot', 'aria-hidden': 'true' }),
    label);
}

function classifyCollapsibleAssistant(msg, hasLaterAssistantInTurn, isActiveDshTurn = false) {
  if (!msg || msg.role !== 'assistant') return null;
  if (isActiveDshTurn && !hasLaterAssistantInTurn) return null;
  const rawText = String(msg.text || '');
  const rawThought = String(msg.thought || '');
  const primary = rawText.trim() ? rawText : rawThought;
  if (!primary.trim()) return null;
  const combined = rawText.trim() && rawThought.trim() ? `${rawThought}\n${rawText}` : primary;
  const lines = combined.replace(/\r\n?/g, '\n').split('\n').length;
  const chars = combined.length;
  const kind = msg.kind || '';
  if (kind === 'plan') return { tag: L('执行计划', 'Plan'), lines, previewSource: primary };
  if (kind === 'agent_message') {
    return { tag: rawText.trimStart().startsWith('[群组消息]') ? L('群组消息', 'Group Message') : L('代理通信', 'Agent Message'), lines, previewSource: primary };
  }
  if (kind === 'final') return null;
  const isThoughtStep = Boolean(rawThought.trim()) && !rawText.trim();
  const midTag = isThoughtStep ? L('思考过程', 'Thought') : L('过程输出', 'Intermediate');
  if (kind === 'intermediate') {
    return (isThoughtStep && hasLaterAssistantInTurn) || lines >= INTERMEDIATE_COLLAPSE_LINES || chars >= INTERMEDIATE_COLLAPSE_CHARS
      ? { tag: midTag, lines, previewSource: rawThought.trim() ? rawThought : primary }
      : null;
  }
  if (hasLaterAssistantInTurn && (lines >= LEGACY_MID_COLLAPSE_LINES || chars >= LEGACY_MID_COLLAPSE_CHARS)) {
    return { tag: midTag, lines, previewSource: rawThought.trim() ? rawThought : primary };
  }
  return null;
}

function summarizeCollapsePreview(rawText) {
  const lines = String(rawText || '').replace(/\r\n?/g, '\n').split('\n');
  const cleaned = [];
  for (let i = 0; i < lines.length; i++) {
    let s = lines[i].trim();
    if (!s) continue;
    if (i === 0 && /^\[(?:群组消息|发送给 [^\]]+)\]$/.test(s)) continue;
    if (/^```/.test(s)) continue;
    s = s
      .replace(/^#{1,6}\s+/, '')
      .replace(/^>\s?/, '')
      .replace(/^[-*+]\s+/, '')
      .replace(/\*\*([^*]+)\*\*/g, '$1')
      .replace(/`([^`]+)`/g, '$1')
      .replace(/\s+/g, ' ')
      .trim();
    if (s) {
      cleaned.push(s);
      if (cleaned.length >= 2) break;
    }
  }
  if (!cleaned.length) return L('中间过程输出', 'Intermediate output');
  if (cleaned.length >= 2 && cleaned[0].length <= 24) return `${cleaned[0]} · ${cleaned[1]}`;
  return cleaned[0];
}

function buildCotBlock(sessionId, cotKey, thoughtText, defaultOpen) {
  const clean = String(thoughtText || '').trim();
  if (!clean) return null;
  const lineCount = clean.replace(/\r\n?/g, '\n').split('\n').length;
  const closedKey = `cot-closed:${cotKey}`;
  const isOpen = defaultOpen ? !UI.open.has(closedKey) : UI.open.has(cotKey);
  let bodyRendered = false;
  const bodyEl = h('div', { class: 'dsh-stream-thought-body' });
  const hydrateCot = () => {
    if (bodyRendered) return;
    bodyRendered = true;
    bodyEl.appendChild(renderMarkdown(clean));
  };
  if (isOpen) hydrateCot();
  const summaryEl = h('summary', { class: 'msg-mid-summary' },
    span('msg-mid-tag', L('思考过程', 'Thought')),
    span('msg-mid-preview trunc grow', summarizeCollapsePreview(clean)),
    span('msg-mid-meta tabular', L(`${lineCount} 行`, `${lineCount} lines`)));
  const detailsEl = h('details', {
    class: 'dsh-stream-thought msg-cot-block',
    'data-k': defaultOpen ? null : cotKey,
    open: isOpen,
  }, summaryEl, bodyEl);
  detailsEl.addEventListener('toggle', () => {
    if (detailsEl.open) {
      hydrateCot();
      if (defaultOpen) UI.open.delete(closedKey);
      else UI.open.add(cotKey);
    } else if (defaultOpen) {
      UI.open.add(closedKey);
    } else {
      UI.open.delete(cotKey);
    }
  });
  return detailsEl;
}

function renderMessageCard(s, msg, absSeq, userIdx = null, hasLaterAssistantInTurn = false, ctx = null, isActiveDshTurn = false) {
  if (msg.role === 'system' || isSystemWakePrompt(msg)) {
    const sysKey = `sys:${s.session_id}:${absSeq}:${msg.ts_ms || 0}`;
    const isWake = isSystemWakePrompt(msg);
    const rawSysText = isWake
      ? String(msg.text || '')
        .replace(/^\s*\/[a-z0-9_-]+\s+(?=(?:starfane:\s|\[?starfane handoff\s+H-))/i, '')
        .replace(/^\s*starfane:\s*/i, '')
      : msg.text;
    const parsed = parseSystemCardText(rawSysText);
    const tag = parsed.customTag ? parsed.tag : (isWake ? L('系统唤醒', 'System Wake') : parsed.tag);
    const { preview, body } = parsed;
    const initiallyOpen = UI.open.has(sysKey);
    let bodyRendered = false;
    const bodyWrap = body ? h('div', { class: 'msg-sys-body' }) : null;
    const hydrateSys = () => {
      if (bodyRendered || !bodyWrap) return;
      bodyRendered = true;
      bodyWrap.appendChild(renderMarkdown(body));
    };
    if (initiallyOpen) hydrateSys();
    const summaryEl = h('summary', { class: 'msg-sys-summary' },
      span('msg-sys-tag', tag),
      span('msg-sys-preview trunc grow', preview || L('系统通知', 'System notice')),
      msg.ts_ms ? span('tabular dim', clock(msg.ts_ms)) : null);
    const detailsEl = h('details', { class: 'msg-sys-details', 'data-k': sysKey, open: initiallyOpen },
      summaryEl,
      bodyWrap);
    if (bodyWrap && !initiallyOpen) {
      summaryEl.addEventListener('click', () => { if (!detailsEl.open) hydrateSys(); });
      detailsEl.addEventListener('toggle', () => { if (detailsEl.open) hydrateSys(); });
    }
    return h('article', { class: 'msg-card system', 'data-msg-seq': String(absSeq) }, detailsEl);
  }
  const isUser = msg.role === 'user';
  const tools = Array.isArray(msg.tools) ? msg.tools.filter(Boolean) : [];
  const tKey = `tools:${s.session_id}:${absSeq}:${msg.ts_ms || 0}`;
  const agentName = ctx?.agentName || agentDisplayName(s);
  const agCls = s.custom_agent ? 'custom' : (s.agent || 'x');
  const meLabel = ctx ? ctx.meLabel : modelEffortLabel(s.model, s.effort);
  const cardMeLabel = msg.model ? modelEffortLabel(msg.model, msg.effort) : meLabel;
  const rawThought = !isUser && typeof msg.thought === 'string' ? msg.thought.trim() : '';
  const hasSpokenText = Boolean(msg.text && msg.text.trim());
  const canQuote = !isUser && (hasSpokenText || Boolean(rawThought)) && (ctx ? ctx.canQuoteBase : (!s.is_subagent && s.state !== 'ended'));
  let cardEl;
  const makeQuoteBtn = () => (canQuote ? h('button', {
    type: 'button',
    class: 'msg-quote-btn',
    title: L('引用选中的片段或整条回复到输入框（继续在其下方提问）', 'Quote selection or entire reply into composer to ask follow-up'),
    onmousedown: (e) => e.preventDefault(),
    onclick: () => {
      const sel = window.getSelection?.();
      let rawSel = '';
      if (sel && !sel.isCollapsed && sel.rangeCount > 0 && cardEl) {
        const rng = sel.getRangeAt(0);
        if (cardEl.contains(rng.commonAncestorContainer)) rawSel = sel.toString().trim();
      }
      quoteReplyToComposer(s.session_id, rawSel || (hasSpokenText ? msg.text : rawThought));
    },
  }, L('引用', 'Quote')) : null);

  const delegation = isUser ? null : delegationKindOf(msg);
  const delCls = delegation ? ` is-delegation is-delegation-${delegation}` : '';
  const collapsible = classifyCollapsibleAssistant(msg, hasLaterAssistantInTurn, isActiveDshTurn);
  if (collapsible) {
    const previewSrc = collapsible.previewSource || msg.text || rawThought || '';
    const midKey = `mid:${s.session_id}:${msg.ts_ms || absSeq}:${hashStr(String(previewSrc).slice(0, 120))}`;
    const metaText = L(`${collapsible.lines} 行${tools.length ? ` · ${tools.length} 工具` : ''}`, `${collapsible.lines} lines${tools.length ? ` · ${tools.length} tool${tools.length === 1 ? '' : 's'}` : ''}`);
    const initiallyOpen = UI.open.has(midKey);
    const bodyEl = h('div', { class: 'msg-mid-body' });
    let bodyRendered = false;
    const summaryEl = h('summary', { class: 'msg-mid-summary' },
      h('i', { class: `dot ${delegation ? 'msg-delegation-dot' : `agent-dot-${s.agent || 'x'}`}` }),
      span('msg-mid-tag', collapsible.tag),
      span('msg-mid-preview trunc grow', summarizeCollapsePreview(previewSrc)),
      span('msg-mid-meta tabular', metaText),
      msg.ts_ms ? span('tabular dim', clock(msg.ts_ms)) : null);
    const detailsEl = h('details', { class: 'msg-mid-details', 'data-k': midKey, open: initiallyOpen },
      summaryEl,
      bodyEl);
    const hydrateMid = () => {
      if (bodyRendered) return;
      bodyRendered = true;
      const collapseBtn = collapsible.lines >= 16 ? h('button', {
        type: 'button',
        class: 'msg-mid-collapse-btn',
        onclick: () => {
          detailsEl.open = false;
          UI.open.delete(midKey);
          detailsEl.scrollIntoView({ block: 'nearest' });
        },
      }, L(`收起${collapsible.tag}`, `Collapse ${collapsible.tag}`)) : null;
      bodyEl.append(
        h('div', { class: 'msg-mid-body-head' },
          h('span', { class: 'row' },
            span(`tag a-${agCls}`, agentName),
            cardMeLabel ? span('mono muted', cardMeLabel) : null,
            buildDelegationPill(delegation)),
          h('span', { class: 'row' }, makeQuoteBtn())),
      );
      if (rawThought && hasSpokenText) {
        const innerCot = buildCotBlock(s.session_id, `cot:${s.session_id}:${absSeq}:${msg.ts_ms || 0}`, rawThought, true);
        if (innerCot) bodyEl.appendChild(innerCot);
      } else if (rawThought) {
        bodyEl.appendChild(renderMarkdown(rawThought));
      }
      if (hasSpokenText) {
        bodyEl.appendChild(renderMarkdown(msg.text));
      }
      if (tools.length) {
        bodyEl.appendChild(h('details', { class: 'msg-tools', 'data-k': tKey, open: UI.open.has(tKey) },
          h('summary', null, L(`调用了 ${tools.length} 个工具`, `Used ${tools.length} tool${tools.length === 1 ? '' : 's'}`)),
          h('div', { class: 'msg-tool-list' }, tools.map((t) => span('tag mono', t)))));
      }
      if (collapseBtn) bodyEl.appendChild(collapseBtn);
    };
    if (initiallyOpen) hydrateMid();
    else {
      summaryEl.addEventListener('click', () => { if (!detailsEl.open) hydrateMid(); });
      detailsEl.addEventListener('toggle', () => { if (detailsEl.open) hydrateMid(); });
    }
    cardEl = h('article', {
      class: `msg-card intermediate${delCls}`,
      'data-msg-seq': String(absSeq),
      'data-delegation': delegation || null,
    }, detailsEl);
    return cardEl;
  }

  const turnIdxEl = isUser && userIdx != null ? span('turn-idx', `#${userIdx}`) : null;
  const sessionMeSlot = (!isUser && !msg.model)
    ? h('span', { class: 'mono muted msg-model-lbl', hidden: !meLabel }, meLabel || '')
    : null;
  const cotEl = rawThought
    ? buildCotBlock(
      s.session_id,
      `cot:${s.session_id}:${absSeq}:${msg.ts_ms || 0}`,
      rawThought,
      isActiveDshTurn || !hasSpokenText,
    )
    : null;
  cardEl = h('article', {
    class: `msg-card ${isUser ? 'user' : 'assistant'}${delCls}`,
    id: isUser && userIdx != null ? `turn-u-${userIdx}` : null,
    'data-msg-seq': String(absSeq),
    'data-delegation': delegation || null,
  },
  h('div', { class: 'msg-head' },
    isUser
      ? h('span', { class: 'row' }, span('msg-user-tag', L('你', 'You')), turnIdxEl)
      : h('span', { class: 'row' },
        h('i', { class: `dot agent-dot-${s.agent || 'x'}` }),
        span(`tag a-${agCls}`, agentName),
        sessionMeSlot || (cardMeLabel ? span('mono muted msg-model-lbl', cardMeLabel) : null),
        buildDelegationPill(delegation)),
    h('span', { class: 'row' }, makeQuoteBtn(), msg.ts_ms ? span('tabular dim', clock(msg.ts_ms)) : null)),
  cotEl,
  hasSpokenText
    ? renderMarkdown(msg.text, isUser && s.agent !== 'shell' ? { slashCommand: true } : null)
    : (delegation
      ? h('div', { class: 'msg-delegation-pending' },
        h('i', { class: 'msg-delegation-dot', 'aria-hidden': 'true' }),
        delegation === 'swarm'
          ? L('已派发 Swarm 协作任务，正在后台执行…', 'Delegated to Swarm worker, running in background…')
          : L('已派发子代理，正在后台执行…', 'Delegated to subagent, running in background…'))
      : (!cotEl && tools.length ? h('div', { class: 'muted', style: 'font-size:13px' }, L('正在调用工具…', 'Calling tools…')) : null)),
  tools.length ? h('details', { class: 'msg-tools', 'data-k': tKey, open: UI.open.has(tKey) },
    h('summary', null, L(`调用了 ${tools.length} 个工具`, `Used ${tools.length} tool${tools.length === 1 ? '' : 's'}`)),
    h('div', { class: 'msg-tool-list' }, tools.map((t) => span('tag mono', t)))) : null);
  if (turnIdxEl) cardEl._turnIdxEl = turnIdxEl;
  if (sessionMeSlot) cardEl._sessionMeSlot = sessionMeSlot;
  return cardEl;
}

const MAX_CACHED_TIMELINE_VIEWS = 6;
const TIMELINE_VIEW_CACHE = new Map();
const PROGRESSIVE_CHUNK_THRESHOLD = 4;
const PROGRESSIVE_TAIL_CHUNKS = 2;
const CHUNK_HYDRATE_BUDGET_MS = 6;

function estimateChunkHeightPx(specs) {
  let sum = 24;
  for (let i = 0; i < specs.length; i++) {
    const m = specs[i].msg;
    const len = String(m?.text || m?.thought || '').length;
    sum += 120 + Math.min(1400, Math.ceil(len / 55) * 22) + (m?.tools?.length ? 60 : 0);
  }
  return Math.max(240, Math.min(8000, sum));
}

const timelineChunkResizeObserver = typeof ResizeObserver !== 'undefined'
  ? new ResizeObserver((entries) => {
    for (let i = 0; i < entries.length; i++) {
      const rec = entries[i];
      const el = rec.target;
      if (!el.isConnected || el.dataset.hydrated === '0') continue;
      const h = rec.borderBoxSize?.[0]?.blockSize || rec.contentRect?.height || 0;
      if (h > 40 && Math.abs(h - (el._measuredH || 0)) >= 8) {
        el._measuredH = h;
        el.style.containIntrinsicSize = `auto ${Math.round(h)}px`;
      }
    }
  })
  : null;

function cancelTimelineHydration(tv) {
  if (tv?.hydrateRafId) {
    cancelAnimationFrame(tv.hydrateRafId);
    tv.hydrateRafId = 0;
  }
}

function unobserveTimelineChunks(tv) {
  if (!timelineChunkResizeObserver || !tv?.chunkMap) return;
  for (const entry of tv.chunkMap.values()) {
    timelineChunkResizeObserver.unobserve(entry.el);
  }
}

function parkActiveTimelineView(vp) {
  const tv = vp?._tv;
  if (!tv || !tv.sid) return;
  cancelTimelineHydration(tv);
  const scrollTop = Math.max(0, vp.scrollTop || 0);
  const atBottom = (vp.scrollHeight - scrollTop - vp.clientHeight) < 64;
  TIMELINE_VIEW_CACHE.delete(tv.sid);
  TIMELINE_VIEW_CACHE.set(tv.sid, {
    tv,
    scrollTop,
    atBottom,
    lang: getLang(),
    showSystemWakes: Boolean(UI.showSystemWakes),
  });
  while (TIMELINE_VIEW_CACHE.size > MAX_CACHED_TIMELINE_VIEWS) {
    const oldest = TIMELINE_VIEW_CACHE.keys().next().value;
    if (oldest == null) break;
    const evicted = TIMELINE_VIEW_CACHE.get(oldest);
    if (evicted?.tv) {
      cancelTimelineHydration(evicted.tv);
      unobserveTimelineChunks(evicted.tv);
    }
    TIMELINE_VIEW_CACHE.delete(oldest);
  }
}

function renderTimelineCards(s, list, startSeq = 0) {
  const hasLaterAssistant = new Array(list.length).fill(false);
  let seenAssistantWithContent = false;
  let lastUserIdx = -1;
  for (let i = list.length - 1; i >= 0; i--) {
    const m = list[i];
    if (m.role === 'user') {
      if (lastUserIdx < 0 && !isSystemWakePrompt(m)) lastUserIdx = i;
      seenAssistantWithContent = false;
    } else if (m.role === 'assistant') {
      hasLaterAssistant[i] = seenAssistantWithContent;
      if (String(m.text || '').trim() || String(m.thought || '').trim()) seenAssistantWithContent = true;
    }
  }
  const dshWorking = s.agent === 'dsh' && s.state === 'working';
  const ctx = {
    agentName: agentDisplayName(s),
    meLabel: modelEffortLabel(s.model, s.effort),
    canQuoteBase: !s.is_subagent && s.state !== 'ended',
  };
  let uIdx = 0;
  const outCards = [];
  for (let idx = 0; idx < list.length; idx++) {
    const msg = list[idx];
    const isWake = isSystemWakePrompt(msg);
    if (isWake && !UI.showSystemWakes) continue;
    const userIdx = (msg.role === 'user' && !isWake) ? ++uIdx : null;
    const isActiveDshTurn = dshWorking && msg.role === 'assistant' && idx > lastUserIdx;
    outCards.push(renderMessageCard(
      s,
      msg,
      startSeq + idx,
      userIdx,
      hasLaterAssistant[idx],
      ctx,
      isActiveDshTurn,
    ));
  }
  return outCards;
}

function syncChildrenMinimal(parent, desired) {
  const cur = parent.children;
  const curLen = cur.length;
  const wantLen = desired.length;
  if (curLen === wantLen) {
    let diffIdx = -1;
    let diffCount = 0;
    for (let i = 0; i < wantLen; i++) {
      if (cur[i] !== desired[i]) {
        diffIdx = i;
        diffCount++;
        if (diffCount > 1) break;
      }
    }
    if (diffCount === 0) return;
    if (diffCount === 1) {
      cur[diffIdx].replaceWith(desired[diffIdx]);
      return;
    }
  } else if (wantLen > curLen && curLen > 0) {
    // Fast pure-append check (streaming / new turns at bottom).
    let isAppend = true;
    for (let i = 0; i < curLen; i++) {
      if (cur[i] !== desired[i]) { isAppend = false; break; }
    }
    if (isAppend) {
      const frag = document.createDocumentFragment();
      for (let i = curLen; i < wantLen; i++) frag.appendChild(desired[i]);
      parent.appendChild(frag);
      return;
    }
    // Fast pure-prepend check ("Load earlier" at top).
    const offset = wantLen - curLen;
    let isPrepend = true;
    for (let i = 0; i < curLen; i++) {
      if (cur[i] !== desired[offset + i]) { isPrepend = false; break; }
    }
    if (isPrepend) {
      const frag = document.createDocumentFragment();
      for (let i = 0; i < offset; i++) frag.appendChild(desired[i]);
      parent.prepend(frag);
      return;
    }
  }
  parent.replaceChildren(...desired);
}

function optimisticTurnsFor(sid) {
  return (sid && UI.optimisticTurns.get(sid)) || [];
}

function detectOptimisticDshTurnError(sid, entry) {
  const s = S.sessions.get(sid);
  if (!s || s.agent !== 'dsh' || entry?.status !== 'sent') return '';
  const tr = S.transcripts.get(sid);
  const pv = s.pane ? S.previews.get(pvKeyOf(s.pane, pvModeOf(s.pane))) : null;
  const { rawText } = resolveLiveTailSource(s, tr, pv);
  if (!rawText) return '';
  const lines = formatTerminalText(rawText).replace(/\r\n?/g, '\n').split('\n');
  let endIdx = lines.length - 1;
  while (endIdx >= 0 && (!lines[endIdx].trim() || /^\s*❯\s*$/.test(lines[endIdx]))) endIdx--;
  if (endIdx < 0) return '';
  let promptIdx = -1;
  let promptFirst = '';
  for (let i = endIdx; i >= 0; i--) {
    const m = lines[i].match(/^\s*❯\s+(.+)$/);
    if (m && !isTuiMenuSelectionLine(lines, i, m[1])) {
      promptIdx = i;
      promptFirst = m[1].trim();
      break;
    }
  }
  if (promptIdx < 0) return '';
  const after = lines.slice(promptIdx + 1, endIdx + 1);
  // If normal assistant speech/tools appeared after this prompt without an error at the end, ignore.
  for (let i = after.length - 1; i >= 0; i--) {
    const trimmed = after[i].trim();
    if (!trimmed) continue;
    const em = trimmed.match(/^\[dsh\]\s*(?:turn\s+)?error:\s*(.+)$/i);
    if (!em) return '';
    const plainOpt = normalizeTurnText(String(entry.text || '').replace(/\[(?:图片|粘贴|Image|Paste)\s*#\d+\]/gi, '')).trim();
    const promptNorm = normalizeTurnText(promptFirst);
    const hasImgAtt = Array.isArray(entry.attachments) && entry.attachments.some((a) => a?.kind === 'image');
    if (
      !plainOpt
      || promptNorm.includes(plainOpt.slice(0, Math.min(10, plainOpt.length)))
      || (hasImgAtt && /\[(?:图片|Image)\s*:/i.test(promptFirst))
    ) {
      return em[1].trim();
    }
    return '';
  }
  return '';
}

function isOptimisticSessionActivelyRunning(s) {
  return Boolean(s && ['working', 'starting', 'needs_permission', 'needs_input'].includes(s.state));
}

function optimisticSigOf(sid, lang) {
  const list = optimisticTurnsFor(sid);
  if (!list.length) return '';
  const s = S.sessions.get(sid);
  const isActive = isOptimisticSessionActivelyRunning(s);
  const now = Date.now();
  return `${lang}:${isActive ? 1 : 0}:${list.map((o) => {
    const isSlash = /^\s*\/[a-z0-9_:-]+(?:\s|$)/i.test(o.text || '');
    const dshErr = o.status === 'sent' ? detectOptimisticDshTurnError(sid, o) : '';
    const idleAge = o.status === 'sent' && !isActive ? (now - (o.idle_since_ms || o.created_ms || now)) : 0;
    const isStalled = o.status === 'sent' && !isActive && !dshErr && idleAge >= 6000;
    const showResend = Boolean(dshErr) || (!isSlash && isStalled);
    return `${o.nonce}:${o.status}:${o.sent_while_working ? 1 : 0}:${isStalled ? 1 : 0}:${showResend ? 1 : 0}:${hashStr(dshErr)}`;
  }).join(',')}`;
}

function restoreOptimisticToComposer(sid, removed) {
  if (!sid || !removed) return;
  const dk = `ws:msg:${sid}`;
  const raw = removed.rawBefore ?? removed.text ?? '';
  const C = UI.wsShell?.comp;
  if (C && C.sid === sid && !C.ta.value.trim()) {
    UI.drafts.set(dk, raw);
    C.ta.value = raw;
    C.ta.style.height = 'auto';
    autoGrow(C.ta);
    C.syncTaMetrics?.();
    C.lastSel = { sid, start: raw.length, end: raw.length };
    C.ta.focus({ preventScroll: true });
  } else if (!draft(dk).trim()) {
    UI.drafts.set(dk, raw);
  }
  const atts = Array.isArray(removed.attachments) ? removed.attachments : [];
  if (atts.length) {
    const curAtts = UI.attachments.get(sid) || [];
    const seen = new Set(curAtts.map((a) => a.id));
    UI.attachments.set(sid, [...atts.filter((a) => !seen.has(a.id)), ...curAtts]);
  }
}

function renderOptimisticCard(sid, entry) {
  const s = S.sessions.get(sid);
  const isActive = isOptimisticSessionActivelyRunning(s);
  const isSending = entry.status === 'sending';
  const dshErr = !isSending ? detectOptimisticDshTurnError(sid, entry) : '';
  const idleAge = !isSending && !isActive ? (Date.now() - (entry.idle_since_ms || entry.created_ms || Date.now())) : 0;
  const isStalledIdle = !isSending && !isActive && !dshErr && idleAge >= 6000;
  const chipTone = isSending ? 'is-sending' : (dshErr ? 'is-err' : (isStalledIdle ? 'is-warn' : 'is-sent'));
  const statusLabel = isSending
    ? L('发送中…', 'Sending…')
    : (dshErr
      ? L('终端已收到 · 执行报错（未入记录）', 'Received by terminal · Turn failed')
      : (isActive
        ? (entry.sent_while_working
          ? L('已送达终端 · 排队等待当前轮处理', 'Delivered · Queued for current turn')
          : L('已送达终端 · 思考中…', 'Delivered · Thinking…'))
        : (isStalledIdle
          ? L('已送达终端 · 暂未写入新回复', 'Delivered · No new reply recorded yet')
          : L('已送达终端 · 等待模型启动…', 'Delivered · Waiting for model…'))));
  const isSlash = /^\s*\/[a-z0-9_:-]+(?:\s|$)/i.test(entry.text || '');
  const showResend = Boolean(dshErr) || (!isSlash && isStalledIdle);
  const atts = Array.isArray(entry.attachments) ? entry.attachments : [];
  return h('article', {
    class: `msg-card user is-optimistic is-opt-${entry.status}${dshErr ? ' is-opt-err' : ''}`,
    'data-opt-nonce': entry.nonce,
  },
  h('div', { class: 'msg-head' },
    h('span', { class: 'row' },
      span('msg-user-tag', L('你', 'You')),
      h('span', { class: `msg-opt-chip ${chipTone}` },
        h('i', { class: `msg-opt-dot ${chipTone}`, 'aria-hidden': 'true' }),
        statusLabel),
      showResend ? h('button', {
        type: 'button',
        class: 'msg-opt-resend',
        title: L('将此消息恢复到输入框并重新发送', 'Restore to composer to resend'),
        onclick: () => {
          const removed = removeOptimisticTurn(sid, entry.nonce);
          if (!removed) return;
          restoreOptimisticToComposer(sid, removed);
          notifyOutputUpdated(sid);
          APP.schedule();
        },
      }, dshErr ? L('恢复到输入框重发', 'Restore & Resend') : L('未入记录？重发', 'Not seen · Resend')) : null,
      dshErr ? h('button', {
        type: 'button',
        class: 'msg-opt-dismiss',
        title: L('关闭此条未入记录的提示卡片', 'Dismiss this unrecorded card'),
        onclick: () => {
          if (!removeOptimisticTurn(sid, entry.nonce)) return;
          notifyOutputUpdated(sid);
          APP.schedule();
        },
      }, L('关闭', 'Dismiss')) : null),
    entry.created_ms ? span('tabular dim', clock(entry.created_ms)) : null),
  entry.text ? renderMarkdown(entry.text, { slashCommand: true }) : null,
  dshErr ? h('div', { class: 'msg-opt-err-note' },
    L(`⚠️ DSH 返回错误：${dshErr}`, `⚠️ DSH returned an error: ${dshErr}`)) : null,
  atts.length ? h('div', { class: 'msg-opt-atts' }, atts.map((a) => span(
    'tag mono',
    a.token || a.title || (a.kind === 'image' ? L('图片', 'Image') : L('粘贴片段', 'Paste')),
  ))) : null);
}

function renderOptimisticCards(sid) {
  const list = optimisticTurnsFor(sid);
  return list.length ? list.map((entry) => renderOptimisticCard(sid, entry)) : [];
}

function resolveLiveTailSource(s, tr, pv) {
  const trTail = typeof tr?.live_tail === 'string'
    ? { text: tr.live_tail, hash: hashStr(tr.live_tail), updatedMs: tr.liveTailUpdatedMs || tr.updatedMs || 0 }
    : null;
  const mapTail = S.liveTails.get(s.session_id) || null;
  const sseTail = trTail && mapTail
    ? (trTail.updatedMs >= mapTail.updatedMs ? trTail : mapTail)
    : (trTail || mapTail);
  const paneWidth = pv?.paneWidth || 0;
  const useSse = Boolean(sseTail && typeof sseTail.text === 'string' && (!pv?.text || sseTail.updatedMs >= (pv.updatedMs || 0)));
  if (useSse) return { rawText: sseTail.text, hashPart: `sse:${sseTail.hash}`, paneWidth };
  return { rawText: pv?.text || '', hashPart: pv?.hash || '', paneWidth };
}

const DSH_STREAM_MARKER_RE = /^(?:\[thought\]\s?|●(?:\s|$)|\s*⎿(?:\s|$)|\s*[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s*Thinking|\[(?:dsh|deepseek-harness|permission)\]|Permission\s*$|Requesting permission for:|\^C\b)/i;
const DSH_SPINNER_RE = /^\s*[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s*Thinking(?:…|\.\.\.)?(?:\s*\([^)]*\))?\s*$/i;
const DSH_PERM_START_RE = /^(?:\[permission\]\s+Allow\b|Permission\s*$|Requesting permission for:)/i;
const DSH_TOOL_CALL_RE = /^●\s+([a-zA-Z0-9_.:/-]+\(.*\))\s*$/;

function terminalCharCols(cp) {
  if (!cp || cp < 0x20 || (cp >= 0x0300 && cp <= 0x036f)) return 0;
  return (cp >= 0x1100 && (
    cp <= 0x115f || cp === 0x2329 || cp === 0x232a
    || (cp >= 0x2e80 && cp <= 0xa4cf && cp !== 0x303f)
    || (cp >= 0xac00 && cp <= 0xd7a3)
    || (cp >= 0xf900 && cp <= 0xfaff)
    || (cp >= 0xfe10 && cp <= 0xfe19)
    || (cp >= 0xfe30 && cp <= 0xfe6f)
    || (cp >= 0xff00 && cp <= 0xff60)
    || (cp >= 0xffe0 && cp <= 0xffe6)
    || cp >= 0x1f300
  )) ? 2 : 1;
}

function terminalLineCols(line) {
  let cols = 0;
  for (const ch of String(line || '')) {
    cols += terminalCharCols(ch.codePointAt(0) || 0);
  }
  return cols;
}

function inferDshWrapCols(rawLines, paneWidth = 0) {
  let maxCols = 0;
  const widths = new Array(rawLines.length);
  for (let i = 0; i < rawLines.length; i++) {
    const w = terminalLineCols(rawLines[i]);
    widths[i] = w;
    if (w > maxCols) maxCols = w;
  }
  if (Number.isFinite(paneWidth) && paneWidth >= 40) {
    const pw = Math.round(paneWidth);
    return maxCols > pw + 2 ? 0 : pw;
  }
  if (maxCols < 78 || maxCols > 240) return 0;
  let edgeHits = 0;
  for (let i = 0; i < widths.length; i++) {
    if (widths[i] >= maxCols - 1) edgeHits++;
  }
  return edgeHits >= 2 ? maxCols : 0;
}

function unwrapDshProseEntries(entries, wrapCols) {
  if (!entries.length) return '';
  if (!wrapCols || wrapCols < 40) return entries.map((e) => e.text).join('\n').trim();
  const out = [entries[0].text];
  let prevRawCols = entries[0].rawCols;
  let inFence = /^\s*```/.test(entries[0].text);
  for (let i = 1; i < entries.length; i++) {
    const cur = entries[i];
    const curText = cur.text;
    const isFence = /^\s*```/.test(curText);
    const isExplicitBlock = /^(?:#{1,6}\s|[-*+]\s|\d+\.\s|>\s|\|)/.test(curText);
    const canJoin = !inFence
      && !isFence
      && prevRawCols >= wrapCols - 1
      && curText.trim().length > 0
      && !(prevRawCols === wrapCols - 1 && isExplicitBlock)
      && !/^(?:```|#{1,6}\s)/.test(curText);
    if (canJoin) {
      const firstCols = terminalCharCols(curText.codePointAt(0) || 0);
      const prevOut = out[out.length - 1];
      if (prevRawCols === wrapCols - 1 && firstCols === 1 && !/^\s/.test(curText) && !/\s$/.test(prevOut)) {
        out[out.length - 1] = `${prevOut} ${curText}`;
      } else {
        out[out.length - 1] = `${prevOut}${curText}`;
      }
    } else {
      out.push(curText);
    }
    prevRawCols = cur.rawCols;
    if (isFence) inFence = !inFence;
  }
  return out.join('\n').trim();
}

function compactDshMatchKey(str) {
  return String(str || '').replace(/\s+/g, '').toLowerCase();
}

function dshTextMatchesCommitted(stepKey, committedKey, allowSuffix) {
  if (!stepKey && !committedKey) return 'both_empty';
  if (!stepKey || !committedKey) return false;
  if (stepKey === committedKey) return true;
  const minLen = Math.min(stepKey.length, committedKey.length);
  if (minLen >= 16 && (committedKey.includes(stepKey) || stepKey.includes(committedKey))) return true;
  if (allowSuffix && stepKey.length >= 10 && committedKey.endsWith(stepKey)) return true;
  return false;
}

function dshStepMatchesCommitted(step, cm, isSlicedFirstStep) {
  const sT = compactDshMatchKey(step.thoughtText);
  const cT = compactDshMatchKey(cm?.thought);
  const sA = compactDshMatchKey(step.answerText);
  const cA = compactDshMatchKey(cm?.text);
  if (!sT && !sA) return false;
  if (isSlicedFirstStep && sT && !sA && !cT && cA) {
    return dshTextMatchesCommitted(sT, cA, true) === true;
  }
  const tOk = sT
    ? (dshTextMatchesCommitted(sT, cT, isSlicedFirstStep) === true
      || (!cT && isSlicedFirstStep && dshTextMatchesCommitted(sT, cA, true) === true))
    : true;
  const aOk = sA ? dshTextMatchesCommitted(sA, cA, isSlicedFirstStep && !sT) === true : true;
  return tOk && aOk;
}

function extractDshStreamingPreview(s, tr, rawTailText, paneWidth = 0) {
  const hasOpt = s ? hasOptimisticTurn(s.session_id) : false;
  if (!s || s.agent !== 'dsh' || s.custom_agent || (s.state !== 'working' && !hasOpt)) return null;
  if (!rawTailText) return null;
  const formatted = formatTerminalText(rawTailText);
  if (!formatted.trim()) return null;
  const rawLines = formatted.replace(/\r\n?/g, '\n').split('\n');
  let endIdx = rawLines.length - 1;
  while (endIdx >= 0 && !rawLines[endIdx].trim()) endIdx--;
  if (endIdx < 0) return null;
  if (/^\s*❯\s*$/.test(rawLines[endIdx])) return null;

  const wrapCols = inferDshWrapCols(rawLines, paneWidth);

  let promptIdx = -1;
  let promptLine1 = '';
  for (let i = endIdx; i >= 0; i--) {
    const m = rawLines[i].match(/^\s*❯(?:\s+(.*))?$/);
    if (!m) continue;
    if (isTuiMenuSelectionLine(rawLines, i, m[1] || '')) continue;
    promptIdx = i;
    promptLine1 = String(m[1] || '').trim();
    break;
  }

  if (s.state !== 'working' && hasOpt) {
    // Before session state flips to `working`, only preview if the tail matches the newly sent prompt or active spinner.
    const bottomTrimmed = rawLines[endIdx].trim();
    const optList = optimisticTurnsFor(s.session_id);
    const latestOptNorm = optList.length ? normalizeTurnText(optList[optList.length - 1]?.text || '') : '';
    const promptMatchesOpt = Boolean(promptLine1 && latestOptNorm && latestOptNorm.startsWith(normalizeTurnText(promptLine1)));
    if (!promptMatchesOpt && !DSH_SPINNER_RE.test(bottomTrimmed)) return null;
  }

  const promptEchoLines = promptLine1 ? [promptLine1] : [];
  let bodyLines;
  if (promptIdx >= 0) {
    const afterPrompt = rawLines.slice(promptIdx + 1, endIdx + 1);
    const firstMarkerIdx = afterPrompt.findIndex((l) => DSH_STREAM_MARKER_RE.test(l));
    if (firstMarkerIdx < 0) return null;
    for (let i = 0; i < firstMarkerIdx; i++) {
      if (afterPrompt[i].trim() || promptEchoLines.length) promptEchoLines.push(afterPrompt[i]);
    }
    bodyLines = afterPrompt.slice(firstMarkerIdx);
  } else {
    bodyLines = rawLines
      .slice(0, endIdx + 1)
      .filter((l) => !/^\[deepseek-harness\]\s+connected\b/i.test(l.trim()));
  }

  let committedAsst = [];
  if (
    tr?.state === 'ok'
    && tr.source === 'transcript'
    && Array.isArray(tr.messages)
    && tr.messages.length > 0
    && !hasOpt
  ) {
    let lastUserIdx = -1;
    for (let i = tr.messages.length - 1; i >= 0; i--) {
      if (tr.messages[i]?.role === 'user') {
        lastUserIdx = i;
        break;
      }
    }
    if (lastUserIdx >= 0) {
      committedAsst = tr.messages.slice(lastUserIdx + 1).filter((m) => m?.role === 'assistant');
    }
  }

  const steps = [];
  let curStep = { thoughtParts: [], answerEntries: [], tools: [], toolOutputs: [] };
  let curThoughtEntries = [];
  const flushThoughtSegment = () => {
    if (!curThoughtEntries.length) return;
    const seg = unwrapDshProseEntries(curThoughtEntries, wrapCols);
    curThoughtEntries = [];
    if (seg) curStep.thoughtParts.push(seg);
  };
  const flushStep = () => {
    flushThoughtSegment();
    const stepThought = curStep.thoughtParts.join('\n\n').trim();
    const stepAnswer = unwrapDshProseEntries(curStep.answerEntries, wrapCols);
    if (stepThought || stepAnswer || curStep.tools.length || curStep.toolOutputs.length) {
      steps.push({
        thoughtText: stepThought,
        answerText: stepAnswer,
        tools: curStep.tools,
        toolOutputs: curStep.toolOutputs,
      });
    }
    curStep = { thoughtParts: [], answerEntries: [], tools: [], toolOutputs: [] };
  };
  let sawSpinner = false;
  let section = 'none';

  const findNextContentLine = (fromIdx) => {
    for (let j = fromIdx + 1; j < bodyLines.length; j++) {
      const cand = bodyLines[j].trim();
      if (!cand || DSH_SPINNER_RE.test(cand)) continue;
      return bodyLines[j];
    }
    return null;
  };

  for (let i = 0; i < bodyLines.length; i++) {
    const line = bodyLines[i];
    const trimmed = line.trim();
    if (DSH_SPINNER_RE.test(trimmed)) {
      sawSpinner = true;
      continue;
    }
    if (DSH_PERM_START_RE.test(trimmed)) break;
    if (/^(?:\^C\s*\[cancelling turn\]|Esc\s*\[cancelling turn\]|\[deepseek-harness\]\s+)/i.test(trimmed)) continue;
    const dshTurnErr = trimmed.match(/^\[dsh\]\s*(?:turn\s+)?error:\s*(.+)$/i);
    if (dshTurnErr) {
      flushThoughtSegment();
      section = 'answer';
      curStep.answerEntries.push({
        text: L(`> ⚠️ **DSH 执行错误**：${dshTurnErr[1].trim()}`, `> ⚠️ **DSH turn error**: ${dshTurnErr[1].trim()}`),
        rawCols: 0,
      });
      continue;
    }
    const rawCols = wrapCols ? terminalLineCols(line) : 0;
    if (/^\[thought\](?:\s|$)/.test(line)) {
      flushThoughtSegment();
      if (curStep.tools.length || curStep.toolOutputs.length || curStep.answerEntries.length) {
        flushStep();
      }
      section = 'thought';
      curThoughtEntries.push({ text: line.replace(/^\[thought\]\s?/, ''), rawCols });
      continue;
    }
    if (/^\s*⎿(?:\s|$)/.test(line)) {
      flushThoughtSegment();
      section = 'tool';
      const outDesc = trimmed.replace(/^⎿\s*/, '').trim();
      if (outDesc) curStep.toolOutputs.push(outDesc);
      continue;
    }
    if (/^●(?:\s|$)/.test(line)) {
      flushThoughtSegment();
      const nextLine = findNextContentLine(i);
      const isToolCall = (nextLine !== null && /^\s*⎿(?:\s|$)/.test(nextLine))
        || (nextLine === null && DSH_TOOL_CALL_RE.test(trimmed));
      if (isToolCall) {
        const toolDesc = trimmed.replace(/^●\s+/, '').trim();
        if (toolDesc) curStep.tools.push(toolDesc);
        section = 'tool';
        continue;
      }
      if (curStep.tools.length || curStep.toolOutputs.length) {
        flushStep();
      }
      section = 'answer';
      curStep.answerEntries.push({ text: line.replace(/^●\s?/, ''), rawCols });
      continue;
    }
    if (section === 'thought') {
      curThoughtEntries.push({ text: line, rawCols });
    } else if (section === 'answer') {
      curStep.answerEntries.push({ text: line, rawCols });
    } else if (section === 'none' && promptIdx < 0 && trimmed) {
      // In DSH bridges, spoken responses always carry `● `; unprefixed top-of-window lines when
      // `❯` scrolled off are sliced `[thought]` continuations and must not leak as answer prose.
      section = 'thought';
      curThoughtEntries.push({ text: line, rawCols });
    }
  }
  flushStep();

  let activeSteps = steps;
  if (committedAsst.length > 0 && activeSteps.length > 0) {
    let lastMatchedIdx = -1;
    let matchedCi = -1;
    const minCi = Math.max(0, committedAsst.length - 16);
    for (let si = activeSteps.length - 1; si >= 0 && lastMatchedIdx < 0; si--) {
      const isSlicedFirst = promptIdx < 0 && si === 0;
      for (let ci = committedAsst.length - 1; ci >= minCi; ci--) {
        if (dshStepMatchesCommitted(activeSteps[si], committedAsst[ci], isSlicedFirst)) {
          lastMatchedIdx = si;
          matchedCi = ci;
          break;
        }
      }
    }
    // Advance past any immediately following pure tool-only committed steps.
    while (
      lastMatchedIdx >= 0
      && lastMatchedIdx + 1 < activeSteps.length
      && matchedCi + 1 < committedAsst.length
    ) {
      const nextStep = activeSteps[lastMatchedIdx + 1];
      const nextCm = committedAsst[matchedCi + 1];
      if (!nextStep.thoughtText && !nextStep.answerText && !nextCm?.thought && !nextCm?.text && (nextCm?.tools?.length || 0) > 0) {
        lastMatchedIdx++;
        matchedCi++;
      } else {
        break;
      }
    }
    // If prompt scrolled off and `activeSteps[0]` is a completed orphan tool-output tail whose
    // `[thought]` scrolled off above line 0, drop that completed tool tail.
    if (
      lastMatchedIdx < 0
      && promptIdx < 0
      && !activeSteps[0].thoughtText
      && !activeSteps[0].answerText
      && activeSteps[0].toolOutputs.length >= activeSteps[0].tools.length
      && (committedAsst[committedAsst.length - 1]?.tools?.length || 0) > 0
    ) {
      lastMatchedIdx = 0;
    }
    if (lastMatchedIdx >= 0) {
      const matchedStep = activeSteps[lastMatchedIdx];
      const hasInFlightTool = lastMatchedIdx === activeSteps.length - 1
        && matchedStep.tools.length > matchedStep.toolOutputs.length;
      if (hasInFlightTool) {
        activeSteps = [{
          thoughtText: '',
          answerText: '',
          tools: matchedStep.tools.slice(matchedStep.toolOutputs.length),
          toolOutputs: [],
        }];
      } else {
        activeSteps = activeSteps.slice(lastMatchedIdx + 1);
      }
    }
  }

  const thoughtText = activeSteps.map((st) => st.thoughtText).filter(Boolean).join('\n\n').trim();
  const answerText = activeSteps.map((st) => st.answerText).filter(Boolean).join('\n\n').trim();
  const tools = activeSteps.flatMap((st) => st.tools);
  const toolOutputs = activeSteps.flatMap((st) => st.toolOutputs).slice(-6);
  const promptText = promptEchoLines.join('\n').trim();

  if (!thoughtText && !answerText && !tools.length) {
    if (sawSpinner) {
      return {
        thoughtText: '',
        answerText: '',
        tools: [],
        toolOutputs: [],
        thinkingOnly: true,
        promptText,
        sig: `spin:${getLang()}`,
      };
    }
    return null;
  }

  return {
    thoughtText,
    answerText,
    tools,
    toolOutputs,
    thinkingOnly: false,
    promptText,
    sig: `${hashStr(thoughtText)}:${hashStr(answerText)}:${hashStr(tools.join('|'))}:${hashStr(toolOutputs.join('|'))}:${getLang()}`,
  };
}

function renderDshStreamingCard(s, preview) {
  const agentName = agentDisplayName(s);
  const meLabel = modelEffortLabel(s.model, s.effort);
  const statusText = preview.thinkingOnly
    ? L('深度思考中…', 'Thinking…')
    : (preview.answerText
      ? L('实时生成中…', 'Streaming…')
      : (preview.tools.length ? L('工具执行中…', 'Running tools…') : L('思考推理中…', 'Reasoning…')));
  let thoughtEl = null;
  if (preview.thoughtText) {
    const closedKey = `dsh-thought-closed:${s.session_id}`;
    const lineCount = preview.thoughtText.split('\n').length;
    const isOpen = !UI.open.has(closedKey);
    thoughtEl = h('details', {
      class: 'dsh-stream-thought',
      open: isOpen,
      ontoggle: (ev) => {
        if (ev.currentTarget.open) UI.open.delete(closedKey);
        else UI.open.add(closedKey);
      },
    },
    h('summary', { class: 'msg-mid-summary' },
      span('msg-mid-tag', L('思考过程', 'Thought')),
      span('msg-mid-preview trunc grow', summarizeCollapsePreview(preview.thoughtText)),
      span('msg-mid-meta tabular', L(`${lineCount} 行`, `${lineCount} lines`))),
    h('div', { class: 'dsh-stream-thought-body' }, renderMarkdown(preview.thoughtText)));
  }
  const toolOuts = Array.isArray(preview.toolOutputs) ? preview.toolOutputs : [];
  return h('article', {
    class: 'msg-card assistant is-dsh-streaming',
    'data-dsh-stream': '1',
  },
  h('div', { class: 'msg-head' },
    h('span', { class: 'row' },
      h('i', { class: 'dot agent-dot-dsh' }),
      span('tag a-dsh', agentName),
      meLabel ? span('mono muted msg-model-lbl', meLabel) : null,
      h('span', { class: 'msg-stream-pill' },
        h('i', { class: 'msg-opt-dot is-sending', 'aria-hidden': 'true' }),
        statusText))),
  thoughtEl,
  preview.answerText
    ? renderMarkdown(preview.answerText)
    : (preview.thinkingOnly
      ? h('div', { class: 'muted', style: 'font-size:13.5px' }, L('正在思考并准备输出（按 Esc 可中断）…', 'Thinking and preparing response (press Esc to cancel)…'))
      : null),
  preview.tools.length
    ? h('div', { class: 'msg-tool-list', style: 'margin-top:10px' }, preview.tools.map((t) => span('tag mono', t)))
    : null,
  toolOuts.length
    ? h('div', { class: 'dsh-tool-step-out mono muted' }, toolOuts.map((o) => h('div', { class: 'trunc' }, `⎿ ${o}`)))
    : null);
}

function patchDshStreamSlot(tv, s, preview, streamSig) {
  tv.streamSig = streamSig;
  if (!preview) {
    if (tv.streamSlot.childNodes.length) tv.streamSlot.replaceChildren();
    return;
  }
  tv.streamSlot.replaceChildren(renderDshStreamingCard(s, preview));
}

function createTimelineView(sid) {
  const alertSlot = h('div', { class: 'timeline-slot timeline-alert-slot' });
  const lineageSlot = h('div', { class: 'timeline-slot timeline-lineage-slot' });
  const historySlot = h('div', { class: 'timeline-slot timeline-history-slot' });
  const chunksEl = h('div', { class: 'timeline-chunks' });
  const optimisticSlot = h('div', { class: 'timeline-slot timeline-optimistic-slot' });
  const streamSlot = h('div', { class: 'timeline-slot timeline-stream-slot' });
  const tailSlot = h('div', { class: 'timeline-slot timeline-tail-slot' });
  const root = h('div', { class: 'timeline' }, alertSlot, lineageSlot, historySlot, chunksEl, optimisticSlot, streamSlot, tailSlot);
  return {
    sid,
    root,
    alertSlot,
    lineageSlot,
    historySlot,
    chunksEl,
    optimisticSlot,
    streamSlot,
    tailSlot,
    chunkMap: new Map(),
    chunkOrder: [],
    hydrateRafId: 0,
    errSig: '',
    lineageSig: '',
    historySig: '',
    messagesSig: '',
    optSig: '',
    streamSig: '',
    tailSig: '',
    tailKey: '',
    tailDetails: null,
    tailSummary: null,
    tailPre: null,
    pendingTailText: null,
    prevAutoOpenTail: false,
    tailProgrammaticOpen: null,
  };
}

function hydrateChunkSpecs(entry, specs, s, ctx) {
  const nextCardsMap = new Map();
  const desiredCards = [];
  const userTurns = [];
  for (let j = 0; j < specs.length; j++) {
    const sp = specs[j];
    let cardEl = entry.cards.get(sp.absSeq);
    if (cardEl && cardEl._cardSig === sp.cardSig) {
      if (sp.userIdx != null && cardEl._userIdx !== sp.userIdx) {
        cardEl.id = `turn-u-${sp.userIdx}`;
        if (cardEl._turnIdxEl) cardEl._turnIdxEl.textContent = `#${sp.userIdx}`;
        cardEl._userIdx = sp.userIdx;
      }
      if (cardEl._sessionMeSlot) {
        const wantMe = ctx.meLabel || '';
        if (cardEl._sessionMeSlot.textContent !== wantMe) cardEl._sessionMeSlot.textContent = wantMe;
        cardEl._sessionMeSlot.hidden = !wantMe;
      }
    } else {
      cardEl = renderMessageCard(s, sp.msg, sp.absSeq, sp.userIdx, sp.hasLater, ctx, Boolean(sp.isActiveDshTurn));
      cardEl._cardSig = sp.cardSig;
      cardEl._absSeq = sp.absSeq;
      cardEl._userIdx = sp.userIdx;
    }
    nextCardsMap.set(sp.absSeq, cardEl);
    desiredCards.push(cardEl);
    if (sp.userIdx != null) userTurns.push({ idx: sp.userIdx, el: cardEl });
  }
  entry.cards = nextCardsMap;
  entry.userTurns = userTurns;
  entry.hydrated = true;
  entry.pendingSpecs = null;
  entry.pendingSession = null;
  entry.pendingCtx = null;
  entry.el.dataset.hydrated = '1';
  if (entry.el.style.minHeight) entry.el.style.minHeight = '';
  syncChildrenMinimal(entry.el, desiredCards);
  if (timelineChunkResizeObserver && entry.el.isConnected) {
    timelineChunkResizeObserver.observe(entry.el);
  }
}

function hydrateChunkNow(entry) {
  if (!entry || entry.hydrated || !entry.pendingSpecs || !entry.pendingSession || !entry.pendingCtx) return false;
  hydrateChunkSpecs(entry, entry.pendingSpecs, entry.pendingSession, entry.pendingCtx);
  return true;
}

function scheduleDeferredChunkHydration(tv) {
  if (!tv || tv.hydrateRafId) return;
  const hasUnhydrated = tv.chunkOrder.some((cid) => {
    const entry = tv.chunkMap.get(cid);
    return entry && !entry.hydrated;
  });
  if (!hasUnhydrated) return;

  const step = () => {
    tv.hydrateRafId = 0;
    if (!tv.root?.isConnected) return;
    const t0 = typeof performance !== 'undefined' ? performance.now() : Date.now();
    let hydratedAny = false;
    for (let i = tv.chunkOrder.length - 1; i >= 0; i--) {
      const entry = tv.chunkMap.get(tv.chunkOrder[i]);
      if (!entry || entry.hydrated) continue;
      hydrateChunkNow(entry);
      hydratedAny = true;
      const elapsed = (typeof performance !== 'undefined' ? performance.now() : Date.now()) - t0;
      if (elapsed >= CHUNK_HYDRATE_BUDGET_MS) break;
    }
    if (hydratedAny) {
      for (let i = tv.chunkOrder.length - 1; i >= 0; i--) {
        const entry = tv.chunkMap.get(tv.chunkOrder[i]);
        if (entry && !entry.hydrated) {
          scheduleDeferredChunkHydration(tv);
          return;
        }
      }
    }
  };
  tv.hydrateRafId = requestAnimationFrame(step);
}

function reconcileTimelineChunks(tv, s, tr) {
  cancelTimelineHydration(tv);
  const list = tr.messages;
  const startSeq = Number.isFinite(tr.startSeq) ? tr.startSeq : 0;
  const n = list.length;
  const hasLaterAssistant = new Array(n).fill(false);
  let seenAssistantWithContent = false;
  let lastUserIdx = -1;
  for (let i = n - 1; i >= 0; i--) {
    const m = list[i];
    if (m.role === 'user') {
      if (lastUserIdx < 0 && !isSystemWakePrompt(m)) lastUserIdx = i;
      seenAssistantWithContent = false;
    } else if (m.role === 'assistant') {
      hasLaterAssistant[i] = seenAssistantWithContent;
      if (String(m.text || '').trim() || String(m.thought || '').trim()) seenAssistantWithContent = true;
    }
  }
  const dshWorking = s.agent === 'dsh' && s.state === 'working';
  const ctx = {
    agentName: agentDisplayName(s),
    meLabel: modelEffortLabel(s.model, s.effort),
    canQuoteBase: !s.is_subagent && s.state !== 'ended',
  };
  const lang = getLang();
  const cardCtxSig = `${ctx.canQuoteBase ? 1 : 0}|${sessionAgentId(s)}|${UI.showSystemWakes ? 1 : 0}|${lang}`;
  const chunkSpecs = new Map();
  const chunkOrder = [];
  let baseUserIdx = 0;
  if (startSeq > 0 && Array.isArray(tr.userPrompts)) {
    for (let i = 0; i < tr.userPrompts.length; i++) {
      const p = tr.userPrompts[i];
      if (p && Number.isFinite(p.seq) && p.seq < startSeq && !isSystemWakePrompt(p.text || '')) {
        baseUserIdx++;
      }
    }
  }
  let uIdx = baseUserIdx;
  for (let i = 0; i < n; i++) {
    const msg = list[i];
    const isWake = isSystemWakePrompt(msg);
    if (isWake && !UI.showSystemWakes) continue;
    const absSeq = startSeq + i;
    const chunkId = Math.floor(absSeq / TIMELINE_CHUNK_SIZE);
    let arr = chunkSpecs.get(chunkId);
    if (!arr) {
      arr = [];
      chunkSpecs.set(chunkId, arr);
      chunkOrder.push(chunkId);
    }
    const userIdx = (msg.role === 'user' && !isWake) ? ++uIdx : null;
    const hasLater = hasLaterAssistant[i];
    const isActiveDshTurn = dshWorking && msg.role === 'assistant' && i > lastUserIdx;
    const effectiveHasLater = msg.role === 'assistant' && (!msg.kind || Boolean(msg.thought)) && hasLater;
    const cardSig = `${hashMessage(msg)}|${delegationKindOf(msg) || ''}|${effectiveHasLater ? 1 : 0}|${isActiveDshTurn ? 1 : 0}|${cardCtxSig}`;
    arr.push({ absSeq, msg, userIdx, hasLater, isActiveDshTurn, cardSig });
  }

  for (const [cid, entry] of [...tv.chunkMap.entries()]) {
    if (!chunkSpecs.has(cid)) {
      if (timelineChunkResizeObserver) timelineChunkResizeObserver.unobserve(entry.el);
      entry.el.remove();
      tv.chunkMap.delete(cid);
    }
  }

  const useProgressive = chunkOrder.length > PROGRESSIVE_CHUNK_THRESHOLD;
  const eagerFromIdx = Math.max(0, chunkOrder.length - PROGRESSIVE_TAIL_CHUNKS);
  const desiredChunkEls = [];
  let hasDeferred = false;

  for (let ci = 0; ci < chunkOrder.length; ci++) {
    const cid = chunkOrder[ci];
    const specs = chunkSpecs.get(cid);
    let entry = tv.chunkMap.get(cid);
    const isNew = !entry;
    if (!entry) {
      entry = {
        el: h('div', { class: 'timeline-chunk', 'data-chunk-id': String(cid) }),
        cards: new Map(),
        userTurns: [],
        userTurnIdxs: [],
        hydrated: false,
        pendingSpecs: null,
        pendingSession: null,
        pendingCtx: null,
      };
      tv.chunkMap.set(cid, entry);
    }
    const turnIdxs = [];
    for (let j = 0; j < specs.length; j++) {
      if (specs[j].userIdx != null) turnIdxs.push(specs[j].userIdx);
    }
    entry.userTurnIdxs = turnIdxs;

    const shouldHydrateNow = !useProgressive || ci >= eagerFromIdx || (!isNew && entry.hydrated);
    if (shouldHydrateNow) {
      if (!entry.el._measuredH) {
        const estH = estimateChunkHeightPx(specs);
        entry.el.style.containIntrinsicSize = `auto ${estH}px`;
      }
      hydrateChunkSpecs(entry, specs, s, ctx);
    } else {
      const estH = estimateChunkHeightPx(specs);
      entry.hydrated = false;
      entry.pendingSpecs = specs;
      entry.pendingSession = s;
      entry.pendingCtx = ctx;
      entry.el.dataset.hydrated = '0';
      entry.el.style.containIntrinsicSize = `auto ${estH}px`;
      entry.el.style.minHeight = `${estH}px`;
      hasDeferred = true;
    }
    desiredChunkEls.push(entry.el);
  }
  tv.chunkOrder = chunkOrder;
  syncChildrenMinimal(tv.chunksEl, desiredChunkEls);
  if (timelineChunkResizeObserver) {
    for (let ci = 0; ci < chunkOrder.length; ci++) {
      const entry = tv.chunkMap.get(chunkOrder[ci]);
      if (entry?.hydrated) timelineChunkResizeObserver.observe(entry.el);
    }
  }
  if (hasDeferred) scheduleDeferredChunkHydration(tv);
}

function patchLiveTail(tv, s, rawTailText, autoOpenTail, tailSig) {
  tv.tailSig = tailSig;
  const tailText = rawTailText ? extractLiveTail(rawTailText, LIVE_TAIL_LINES) : '';
  const tailKey = `tail:${s.session_id}`;
  if (!tailText) {
    if (tv.tailDetails) {
      tv.tailSlot.replaceChildren();
      tv.tailDetails = null;
      tv.tailSummary = null;
      tv.tailPre = null;
      tv.pendingTailText = null;
      tv.tailKey = '';
      tv.tailProgrammaticOpen = null;
    }
    tv.prevAutoOpenTail = autoOpenTail;
    return;
  }
  const summaryLabel = L(
    `当前终端实时行（${paneDisplayId(s) || 'pane'} · 最近 ${LIVE_TAIL_LINES} 行）`,
    `Live terminal tail (${paneDisplayId(s) || 'pane'} · last ${LIVE_TAIL_LINES} lines)`,
  );
  if (tv.tailDetails && tv.tailKey === tailKey && tv.tailDetails.isConnected) {
    // In-place patch: skip DOM text mutation when collapsed until user opens <details>.
    if (tv.tailSummary.textContent !== summaryLabel) tv.tailSummary.textContent = summaryLabel;
    if (autoOpenTail && !tv.prevAutoOpenTail && !tv.tailDetails.open) {
      tv.tailProgrammaticOpen = true;
      tv.tailDetails.open = true;
    } else if (!autoOpenTail && !UI.open.has(tailKey) && tv.tailDetails.open) {
      tv.tailProgrammaticOpen = false;
      tv.tailDetails.open = false;
    }
    if (tv.tailDetails.open) {
      tv.pendingTailText = null;
      if (tv.tailPre.textContent !== tailText) tv.tailPre.textContent = tailText;
    } else {
      tv.pendingTailText = tailText;
    }
    tv.prevAutoOpenTail = autoOpenTail;
    return;
  }
  const userForcedOpen = UI.open.has(tailKey);
  const openInit = userForcedOpen || autoOpenTail;
  const summaryEl = h('summary', null, summaryLabel);
  const preEl = h('pre', { class: 'term-pre' }, openInit ? tailText : '');
  const detailsEl = h('details', {
    class: 'live-tail',
    open: openInit,
  }, summaryEl, preEl);
  tv.tailProgrammaticOpen = openInit ? true : null;
  detailsEl.addEventListener('toggle', () => {
    if (detailsEl.open && tv.pendingTailText != null && tv.tailPre === preEl) {
      preEl.textContent = tv.pendingTailText;
      tv.pendingTailText = null;
    }
    if (tv.tailProgrammaticOpen === detailsEl.open) {
      tv.tailProgrammaticOpen = null;
      return;
    }
    tv.tailProgrammaticOpen = null;
    if (detailsEl.open) {
      UI.open.add(tailKey);
      if (s.pane) loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: true });
    } else {
      UI.open.delete(tailKey);
    }
  });
  tv.tailSlot.replaceChildren(detailsEl);
  tv.tailDetails = detailsEl;
  tv.tailSummary = summaryEl;
  tv.tailPre = preEl;
  tv.pendingTailText = openInit ? null : tailText;
  tv.tailKey = tailKey;
  tv.prevAutoOpenTail = autoOpenTail;
}

function computeNonTranscriptSig(s, mode, pane, curPvMode, pv, tr, glyphSig, errSig, optSig, dshStreamSig, lang) {
  const staleSig = pv?.staleErr ? hashStr(pv.staleErr) : '';
  const geomSig = `${pv?.paneWidth || 0}:${pv?.canResize === true ? 1 : 0}:${UI.focusMode ? 1 : 0}`;
  if (mode === 'raw') {
    if (!pane) return `raw:nopane:${s.session_id}:${errSig}:${lang}`;
    if (!pv || (pv.state === 'loading' && !pv.text)) return `raw:loading:${pane}:${curPvMode}:${errSig}:${lang}`;
    if (pv.state === 'err' && !pv.text) return `raw:err:${pane}:${curPvMode}:${pv.err}:${errSig}:${lang}`;
    if (!pv.text.trim()) return `raw:empty:${pane}:${curPvMode}:${errSig}:${lang}`;
    return `raw:ok:${pane}:${curPvMode}:${pv.hash}:${staleSig}:${glyphSig}:${geomSig}:${errSig}:${UI.busy.has(`resize:${pane}`) ? 1 : 0}:${UI.busy.has(`pvmore:${pane}`) ? 1 : 0}:${lang}`;
  }
  if (dshStreamSig) {
    return `read:dshstream:${s.session_id}:${dshStreamSig}:${staleSig}:${errSig}:${optSig}:${lang}`;
  }
  if (!pane) {
    if (tr?.state === 'loading' && !optSig) return `read:trload:${s.session_id}:${errSig}:${lang}`;
    if (s.last_message) return `read:last:${s.session_id}:${hashStr(s.last_message)}:${errSig}:${optSig}:${lang}`;
    return `read:empty:${s.session_id}:${errSig}:${optSig}:${lang}`;
  }
  if ((!pv || (pv.state === 'loading' && !pv.text)) && (!tr || tr.state === 'loading') && !optSig) {
    return `read:loading:${s.session_id}:${curPvMode}:${errSig}:${lang}`;
  }
  if (pv?.state === 'err' && !pv.text) return `read:err:${pane}:${curPvMode}:${pv.err}:${errSig}:${optSig}:${lang}`;
  if (!pv?.text?.trim()) return `read:empty:${pane}:${curPvMode}:${errSig}:${optSig}:${lang}`;
  return `read:pv:${pane}:${curPvMode}:${pv.hash}:${staleSig}:${glyphSig}:${errSig}:${UI.busy.has(`pvmore:${pane}`) ? 1 : 0}:${optSig}:${lang}`;
}

function reconcileFallbackTerminalOptimistic(s, tr, pv) {
  if (!s || (tr?.state === 'ok' && tr.source === 'transcript' && Array.isArray(tr.messages) && tr.messages.length > 0)) return false;
  if (!pv?.text?.trim() || !hasOptimisticTurn(s.session_id)) return false;
  const turns = parseTerminalTurnsCached(pv.text, pv.hash, s.agent);
  if (!turns.length) return false;
  return reconcileOptimisticTurns(s.session_id, {
    state: 'ok',
    source: 'terminal',
    pvHash: pv.hash,
    startSeq: 0,
    totalMessages: turns.length,
    messages: turns,
  });
}

export function buildOutputBody(s) {
  const mode = s.agent === 'shell' ? 'raw' : UI.outputMode;
  const pane = s.pane;
  const curPvMode = pane ? pvModeOf(pane) : PREVIEW_STEPS[0];
  const pvKey = pane ? pvKeyOf(pane, curPvMode) : null;
  const pv = pvKey ? S.previews.get(pvKey) : null;
  const tr = S.transcripts.get(s.session_id);
  if (mode === 'reading') reconcileFallbackTerminalOptimistic(s, tr, pv);
  const glyphSig = `${UI.termGlyphMode}:${effectiveGlyphMode()}:${UI.termWrap ? 1 : 0}`;
  const lang = getLang();
  const hid = hostOf(s);
  const hStatus = isRemoteHost(hid) ? (S.hosts.get(hid)?.status || 'online') : 'online';
  const errSig = `${s.state}:${hashStr(s.last_error || '')}:${recoverySigOf(s)}:${UI.busy.has(`ack:${s.session_id}`) ? 1 : 0}:${hStatus}:${UI.busy.has(`probe-host:${hid}`) ? 1 : 0}`;
  const optSig = mode === 'reading' ? optimisticSigOf(s.session_id, lang) : '';
  const optCards = optSig ? renderOptimisticCards(s.session_id) : [];
  const alertBanner = sessionAlertBanner(s);
  const pvStaleBanner = pv?.staleErr
    ? buildStaleBanner(s, pv.staleErr, () => loadPreview(pane, { mode: curPvMode, silent: false }))
    : null;
  const staleSig = pv?.staleErr ? hashStr(pv.staleErr) : '';

  if (mode === 'raw') {
    const rawCls = `raw-shell stack-sm${UI.termWrap ? ' is-wrap' : ''}`;
    if (!pane) {
      return {
        sig: `raw:nopane:${s.session_id}:${errSig}:${lang}`,
        sourceLabel: L('原始终端', 'Raw terminal'),
        node: h('div', { class: rawCls }, alertBanner, emptyState(L('该会话未绑定终端 pane', 'No terminal pane attached'), s.last_message || L('无法抓屏预览原始终端。', 'Cannot capture raw terminal output.'))),
      };
    }
    if (!pv || (pv.state === 'loading' && !pv.text)) {
      return {
        sig: `raw:loading:${pane}:${curPvMode}:${errSig}:${lang}`,
        sourceLabel: L('原始终端', 'Raw terminal'),
        node: h('div', { class: rawCls }, alertBanner, skeleton(6)),
      };
    }
    if (pv.state === 'err' && !pv.text) {
      return {
        sig: `raw:err:${pane}:${curPvMode}:${pv.err}:${errSig}:${lang}`,
        sourceLabel: L('原始终端', 'Raw terminal'),
        node: h('div', { class: rawCls },
          alertBanner,
          buildRawToolbar(pane, curPvMode, 0, pv),
          errorBanner(L(`读取终端失败：${pv.err}`, `Failed to read terminal: ${pv.err}`), L('重试获取终端', 'Retry terminal'), () => loadPreview(pane, { mode: curPvMode, silent: false })),
          s.last_message ? h('div', { class: 'callout' }, h('div', { class: 'sec-h' }, L('最近事件摘要', 'Latest summary')), renderMarkdown(s.last_message)) : null),
      };
    }
    if (!pv.text.trim()) {
      return {
        sig: `raw:empty:${pane}:${curPvMode}:${errSig}:${lang}`,
        sourceLabel: L('原始终端', 'Raw terminal'),
        node: h('div', { class: rawCls }, alertBanner, buildRawToolbar(pane, curPvMode, 0, pv), buildRawKeybar(s), emptyState(L('终端暂无可见输出', 'No visible terminal output'), s.last_message || L('向下方输入框发送一条消息试试。', 'Try sending a message from the composer below.'))),
      };
    }
    const cleanRaw = formatTerminalText(pv.text);
    const actualLines = cleanRaw ? cleanRaw.split('\n').length : 0;
    const termCols = estimateTerminalCols(cleanRaw, pv?.paneWidth);
    const maxCap = UI.focusMode ? 1380 : 1280;
    const shellMaxPx = UI.termWrap
      ? maxCap
      : Math.min(maxCap, Math.max(700, Math.round(termCols * measureTermCharWidth() + 92)));
    const geomSig = `${pv?.paneWidth || 0}:${pv?.canResize === true ? 1 : 0}:${UI.focusMode ? 1 : 0}`;
    return {
      sig: `raw:ok:${pane}:${curPvMode}:${pv.hash}:${staleSig}:${glyphSig}:${geomSig}:${errSig}:${UI.busy.has(`key:${s.session_id}`) ? 1 : 0}:${UI.busy.has(`resize:${pane}`) ? 1 : 0}:${UI.busy.has(`pvmore:${pane}`) ? 1 : 0}:${lang}`,
      sourceLabel: L('原始终端', 'Raw terminal'),
      node: h('div', { class: rawCls, style: `--raw-shell-max:${shellMaxPx}px` },
        alertBanner,
        buildRawToolbar(pane, curPvMode, actualLines, pv),
        pvStaleBanner,
        buildRawOlderBar(pane, pv),
        renderChunkedTerminal(cleanRaw),
        buildRawKeybar(s)),
    };
  }

  if (tr?.state === 'ok' && tr.source === 'transcript' && tr.messages.length > 0) {
    const tv = createTimelineView(s.session_id);
    const trStaleErr = tr.staleErr || pv?.staleErr || '';
    const trStaleBanner = trStaleErr
      ? buildStaleBanner(s, trStaleErr, () => loadSessionOutput(s, { silent: false, forcePreview: Boolean(pv?.staleErr), force: true }))
      : null;
    const alertNodes = [alertBanner, trStaleBanner].filter(Boolean);
    if (alertNodes.length) tv.alertSlot.replaceChildren(...alertNodes);
    const hb = buildHistoryBar(s, tr);
    if (hb) tv.historySlot.replaceChildren(hb);
    reconcileTimelineChunks(tv, s, tr);
    if (optCards.length) tv.optimisticSlot.replaceChildren(...optCards);
    const tailSrc = resolveLiveTailSource(s, tr, pv);
    const dshPreview = extractDshStreamingPreview(s, tr, tailSrc.rawText, tailSrc.paneWidth);
    const streamSig = dshPreview ? `${dshPreview.sig}:${s.model || ''}:${s.effort || ''}` : '';
    patchDshStreamSlot(tv, s, dshPreview, streamSig);
    const autoOpenTail = sessionNeedsLiveTail(s, tr) && !dshPreview;
    patchLiveTail(tv, s, tailSrc.rawText, autoOpenTail, `${tailSrc.hashPart}:${glyphSig}`);
    return {
      sig: `read:tr:${s.session_id}:${tr.hash}:${hashStr(trStaleErr)}:${errSig}:${optSig}:${streamSig}:${UI.showSystemWakes ? 1 : 0}:${lang}`,
      sourceLabel: L('对话记录', 'Transcript'),
      node: tv.root,
    };
  }

  const nonTrTailSrc = resolveLiveTailSource(s, tr, pv);
  const nonTrDshPreview = extractDshStreamingPreview(s, tr, nonTrTailSrc.rawText, nonTrTailSrc.paneWidth);
  if (nonTrDshPreview) {
    clearPendingRewindHandoff(s);
    const streamSig = `${nonTrDshPreview.sig}:${s.model || ''}:${s.effort || ''}`;
    const leadUserCards = optCards.length
      ? optCards
      : (nonTrDshPreview.promptText ? [renderMessageCard(s, { role: 'user', text: nonTrDshPreview.promptText }, 0, 1)] : []);
    return {
      sig: `read:dshstream:${s.session_id}:${streamSig}:${staleSig}:${errSig}:${optSig}:${lang}`,
      sourceLabel: L('实时对话流', 'Live stream'),
      node: h('div', { class: 'timeline' },
        alertBanner,
        pvStaleBanner,
        ...leadUserCards,
        renderDshStreamingCard(s, nonTrDshPreview)),
    };
  }

  if (!pane) {
    if (tr?.state === 'loading' && !optCards.length) return { sig: `read:trload:${s.session_id}:${errSig}:${lang}`, sourceLabel: L('阅读视图', 'Reading view'), node: h('div', { class: 'timeline' }, alertBanner, skeleton(5)) };
    if (s.last_message) return { sig: `read:last:${s.session_id}:${hashStr(s.last_message)}:${errSig}:${optSig}:${lang}`, sourceLabel: L('最近摘要', 'Latest summary'), node: h('div', { class: 'timeline' }, alertBanner, renderMessageCard(s, { role: 'assistant', text: s.last_message }, 0), ...optCards) };
    if (optCards.length) return { sig: `read:empty:${s.session_id}:${errSig}:${optSig}:${lang}`, sourceLabel: L('阅读视图', 'Reading view'), node: h('div', { class: 'timeline' }, alertBanner, ...optCards) };
    return { sig: `read:empty:${s.session_id}:${errSig}:${lang}`, sourceLabel: L('阅读视图', 'Reading view'), node: h('div', { class: 'timeline' }, alertBanner, emptyState(L('暂无可阅读内容', 'Nothing to read yet'), L('该会话尚未产生对话记录且未绑定终端 pane。', 'This session has no transcript yet and no terminal pane attached.'))) };
  }
  if ((!pv || (pv.state === 'loading' && !pv.text)) && (!tr || tr.state === 'loading') && !optCards.length) {
    return { sig: `read:loading:${s.session_id}:${curPvMode}:${errSig}:${lang}`, sourceLabel: L('阅读视图', 'Reading view'), node: h('div', { class: 'timeline' }, alertBanner, skeleton(6)) };
  }
  if (pv?.state === 'err' && !pv.text) {
    return {
      sig: `read:err:${pane}:${curPvMode}:${pv.err}:${errSig}:${optSig}:${lang}`,
      sourceLabel: L('终端 Markdown', 'Terminal Markdown'),
      node: h('div', { class: 'timeline' },
        alertBanner,
        errorBanner(L(`读取终端失败：${pv.err}`, `Failed to read terminal: ${pv.err}`), L('重试获取终端', 'Retry terminal'), () => loadSessionOutput(s, { silent: false, forcePreview: true, force: true })),
        s.last_message ? renderMessageCard(s, { role: 'assistant', text: s.last_message }, 0) : null,
        ...optCards),
    };
  }
  if (!pv?.text?.trim()) {
    if (optCards.length) {
      return { sig: `read:empty:${pane}:${curPvMode}:${errSig}:${optSig}:${lang}`, sourceLabel: L('阅读视图', 'Reading view'), node: h('div', { class: 'timeline' }, alertBanner, ...optCards) };
    }
    if (hasPendingRewindHandoff(s)) {
      return {
        sig: `read:pending-rewind:${s.session_id}:${pane}:${curPvMode}:${errSig}:${lang}`,
        sourceLabel: L('回溯上下文注入中', 'Injecting Rewind Context'),
        node: h('div', { class: 'timeline' },
          alertBanner,
          emptyState(
            L('⏳ 正在启动延续分支并注入回溯上下文…', '⏳ Launching branch & injecting rewind context…'),
            L('已为你保留目标轮次之前的前序对话脉络，待新会话 CLI 就绪后将自动发送并同步到这里（也可切换右上角「终端」查看启动画面）。',
              'Prior turns are queued and will be injected automatically once the CLI reaches idle prompt.'),
          )),
      };
    }
    return { sig: `read:empty:${pane}:${curPvMode}:${errSig}:${lang}`, sourceLabel: L('终端 Markdown', 'Terminal Markdown'), node: h('div', { class: 'timeline' }, alertBanner, emptyState(L('终端暂无可见输出', 'No visible terminal output'), s.last_message || L('向下方输入框发送一条消息试试。', 'Try sending a message from the composer below.'))) };
  }
  const pendingHandoff = hasPendingRewindHandoff(s);
  const turns = parseTerminalTurnsCached(pv.text, pv.hash, s.agent);
  if (turns.length) clearPendingRewindHandoff(s);
  const pendingBanner = pendingHandoff && !turns.length
    ? h('div', { class: 'stale-banner' },
      span('stale-banner-msg', L(
        '⏳ 新会话正在启动就绪中，即将自动注入第 #1 至目标轮次前的回溯上下文…',
        '⏳ Branch session is starting up; prior rewind context will be injected automatically once idle…',
      )))
    : null;
  const fallbackToolbar = buildRawToolbar(pane, curPvMode, pv.text.split('\n').length, pv);
  const pvSig = `read:pv:${pane}:${curPvMode}:${pv.hash}:${staleSig}:${glyphSig}:${errSig}:${pendingBanner ? 1 : 0}:${UI.busy.has(`pvmore:${pane}`) ? 1 : 0}:${optSig}:${UI.showSystemWakes ? 1 : 0}:${lang}`;
  if (!turns.length) {
    return {
      sig: pvSig,
      sourceLabel: L('终端 Markdown', 'Terminal Markdown'),
      node: h('div', { class: 'timeline' },
        alertBanner,
        pendingBanner,
        fallbackToolbar,
        pvStaleBanner,
        buildRawOlderBar(pane, pv),
        h('article', { class: 'msg-card assistant' }, renderChunkedTerminal(formatTerminalText(pv.text))),
        ...optCards),
    };
  }
  return {
    sig: pvSig,
    sourceLabel: L('终端 Markdown', 'Terminal Markdown'),
    node: h('div', { class: 'timeline' }, alertBanner, fallbackToolbar, pvStaleBanner, buildRawOlderBar(pane, pv), renderTimelineCards(s, turns), ...optCards),
  };
}

function createRawShellView(sid, pane) {
  const alertSlot = h('div', { class: 'raw-slot raw-alert-slot' });
  const toolbarSlot = h('div', { class: 'raw-slot raw-toolbar-slot' });
  const staleSlot = h('div', { class: 'raw-slot raw-stale-slot' });
  const olderSlot = h('div', { class: 'raw-slot raw-older-slot' });
  const rv = createRawTerminalView();
  const keybarSlot = h('div', { class: 'raw-slot raw-keybar-slot' });
  const root = h('div', { class: 'raw-shell stack-sm' }, alertSlot, toolbarSlot, staleSlot, olderSlot, rv.root, keybarSlot);
  return {
    sid,
    pane,
    root,
    alertSlot,
    toolbarSlot,
    staleSlot,
    olderSlot,
    rv,
    keybarSlot,
    errSig: '',
    toolbarSig: '',
    staleSig: '',
    olderSig: '',
    textSig: '',
    keybarSig: '',
    actualLines: 0,
    termCols: 80,
  };
}

/**
 * Signature-first, decoupled output viewport synchronizer:
 * - In structured transcript mode, `.timeline-chunks`, `.timeline-optimistic-slot`, and `.live-tail`
 *   are completely decoupled; tail ticks patch `<pre>.textContent` in-place with ZERO `.msg-card`
 *   destruction or Markdown parsing.
 * - Message updates reconcile only changed/appended/prepended cards inside 20-card `.timeline-chunk`s.
 * - In raw terminal mode, `vp._rv` keeps persistent shell and patches 200-line `.term-chunk` blocks
 *   in place without destroying unchanged chunks.
 * - In fallback modes, computes signature BEFORE building any DOM so unchanged renders are O(1).
 */
function syncOutputViewport(vp, s) {
  const mode = s.agent === 'shell' ? 'raw' : UI.outputMode;
  const pane = s.pane;
  const curPvMode = pane ? pvModeOf(pane) : PREVIEW_STEPS[0];
  const pvKey = pane ? pvKeyOf(pane, curPvMode) : null;
  const pv = pvKey ? S.previews.get(pvKey) : null;
  const tr = S.transcripts.get(s.session_id);
  const glyphSig = `${UI.termGlyphMode}:${effectiveGlyphMode()}:${UI.termWrap ? 1 : 0}`;
  const lang = getLang();
  const hid = hostOf(s);
  const hStatus = isRemoteHost(hid) ? (S.hosts.get(hid)?.status || 'online') : 'online';
  const baseErrSig = `${s.state}:${hashStr(s.last_error || '')}:${recoverySigOf(s)}:${UI.busy.has(`ack:${s.session_id}`) ? 1 : 0}:${hStatus}:${UI.busy.has(`probe-host:${hid}`) ? 1 : 0}:${lang}`;
  if (mode === 'reading') reconcileFallbackTerminalOptimistic(s, tr, pv);
  const optSig = mode === 'reading' ? optimisticSigOf(s.session_id, lang) : '';
  if (vp.dataset.sid && vp.dataset.sid !== s.session_id) {
    APP.closeFileLinkPopover?.();
    cancelActiveJump();
  }
  const sameView = vp.dataset.sid === s.session_id && vp.dataset.mode === mode;
  const isTranscript = mode === 'reading' && tr?.state === 'ok' && tr.source === 'transcript' && tr.messages.length > 0;
  const forceBottom = UI.forceScrollBottomSid === s.session_id;
  if (forceBottom) UI.forceScrollBottomSid = null;

  if (isTranscript) {
    vp._rv = null;
    clearPendingRewindHandoff(s);
    const tailSrc = resolveLiveTailSource(s, tr, pv);
    const dshPreview = extractDshStreamingPreview(s, tr, tailSrc.rawText, tailSrc.paneWidth);
    const streamSig = dshPreview ? `${dshPreview.sig}:${s.model || ''}:${s.effort || ''}` : '';
    const autoOpenTail = sessionNeedsLiveTail(s, tr) && !dshPreview;
    const tailOpen = UI.open.has(`tail:${s.session_id}`) || autoOpenTail;
    const staleErr = tr.staleErr || (tailOpen ? (pv?.staleErr || '') : '');
    const errSig = `${baseErrSig}:${hashStr(staleErr)}`;
    const tailSig = `${tailSrc.hashPart}:${glyphSig}:${autoOpenTail ? 1 : 0}:${paneDisplayId(s)}:${lang}`;
    const historySig = `${tr.startSeq}:${tr.totalMessages}:${tr.messages.length}:${tr.userPrompts?.length || 0}:${tr.hasMore ? 1 : 0}:${tr.explicitAll ? 1 : 0}:${tr.autoPollPaused ? 1 : 0}:${tr.latestTotalMessages || 0}:${UI.busy.has(`trmore:${s.session_id}`) ? 1 : 0}:${UI.busy.has(`trall:${s.session_id}`) ? 1 : 0}:${UI.showSystemWakes ? 1 : 0}:${lang}`;
    const lineageSig = `${computeSessionLineageSig(s)}:${lang}`;
    let delSig = '';
    for (let i = 0; i < tr.messages.length; i++) {
      const dk = tr.messages[i]?.delegation;
      if (dk) delSig += `${i}:${dk},`;
    }
    const dshWorkingBit = s.agent === 'dsh' && s.state === 'working' ? 1 : 0;
    const messagesSig = `${s.session_id}:${s.agent}:${s.model || ''}:${s.effort || ''}:${s.is_subagent ? 1 : 0}:${s.state === 'ended' ? 1 : 0}:${dshWorkingBit}:${tr.hash}:${tr.userPrompts?.length || 0}:${delSig}:${UI.showSystemWakes ? 1 : 0}:${lang}`;
    const fullSig = `read:tr:${lineageSig}:${messagesSig}:${optSig}:${streamSig}`;
    const renderAlertNodes = () => [
      sessionAlertBanner(s),
      staleErr ? buildStaleBanner(s, staleErr, () => loadSessionOutput(s, { silent: false, forcePreview: Boolean(pv?.staleErr), force: true })) : null,
    ].filter(Boolean);

    const tv = vp._tv;
    if (sameView && tv && tv.sid === s.session_id && tv.root.isConnected) {
      if (tv.errSig === errSig && tv.lineageSig === lineageSig && tv.historySig === historySig && tv.messagesSig === messagesSig && tv.optSig === optSig && tv.streamSig === streamSig && tv.tailSig === tailSig) {
        if (forceBottom) scrollViewportToBottom(vp);
        return;
      }
      const onlyLiveChanged = tv.errSig === errSig && tv.lineageSig === lineageSig && tv.historySig === historySig && tv.messagesSig === messagesSig && tv.optSig === optSig;
      const jumping = isJumpActive();
      if (onlyLiveChanged) {
        const hadLiveOpen = Boolean(tv.streamSig || tv.tailDetails?.open || dshPreview);
        const atBottom = !jumping && hadLiveOpen && (vp.scrollHeight - vp.scrollTop - vp.clientHeight < 64);
        if (tv.streamSig !== streamSig) {
          patchDshStreamSlot(tv, s, dshPreview, streamSig);
        }
        if (tv.tailSig !== tailSig) {
          patchLiveTail(tv, s, tailSrc.rawText, autoOpenTail, tailSig);
        }
        vp.dataset.sig = fullSig;
        if ((atBottom && (Boolean(dshPreview) || tv.tailDetails?.open)) || forceBottom) {
          vp.scrollTop = vp.scrollHeight;
        }
        syncScrollLatestBtn(vp);
        return;
      }
      const prevHeight = vp.scrollHeight;
      const prevTop = vp.scrollTop;
      const atBottom = !jumping && (prevHeight - prevTop - vp.clientHeight < 64);
      const expandingReading = UI.loadingEarlierSid === s.session_id;
      if (tv.errSig !== errSig) {
        tv.errSig = errSig;
        const nodes = renderAlertNodes();
        if (nodes.length) tv.alertSlot.replaceChildren(...nodes);
        else tv.alertSlot.replaceChildren();
      }
      if (tv.lineageSig !== lineageSig) {
        tv.lineageSig = lineageSig;
        const lb = buildTimelineLineageBanner(s);
        if (lb) tv.lineageSlot.replaceChildren(lb);
        else tv.lineageSlot.replaceChildren();
      }
      if (tv.historySig !== historySig) {
        tv.historySig = historySig;
        const hb = buildHistoryBar(s, tr);
        if (hb) tv.historySlot.replaceChildren(hb);
        else tv.historySlot.replaceChildren();
      }
      if (tv.messagesSig !== messagesSig) {
        tv.messagesSig = messagesSig;
        reconcileTimelineChunks(tv, s, tr);
      }
      if (tv.optSig !== optSig) {
        tv.optSig = optSig;
        const optCards = optSig ? renderOptimisticCards(s.session_id) : [];
        if (optCards.length) tv.optimisticSlot.replaceChildren(...optCards);
        else tv.optimisticSlot.replaceChildren();
      }
      if (tv.streamSig !== streamSig) {
        patchDshStreamSlot(tv, s, dshPreview, streamSig);
      }
      if (tv.tailSig !== tailSig) {
        patchLiveTail(tv, s, tailSrc.rawText, autoOpenTail, tailSig);
      }
      vp.dataset.sig = fullSig;
      if (expandingReading) {
        UI.loadingEarlierSid = null;
        vp.scrollTop = Math.max(0, prevTop + (vp.scrollHeight - prevHeight));
      } else if (jumping && !forceBottom) {
        // Preserve active outline/search jump target during concurrent streaming updates.
      } else if (atBottom || forceBottom) {
        scrollViewportToBottom(vp);
      } else if (vp.scrollTop !== prevTop) {
        vp.scrollTop = prevTop;
      }
      syncScrollLatestBtn(vp);
      return;
    }

    // Fresh mount or LRU-cached TimelineView reuse (session switch, raw->reading, or loading->ready).
    if (vp._tv && vp._tv.sid !== s.session_id) parkActiveTimelineView(vp);
    const cachedEntry = TIMELINE_VIEW_CACHE.get(s.session_id);
    if (cachedEntry && cachedEntry.lang === lang && cachedEntry.showSystemWakes === Boolean(UI.showSystemWakes)) {
      TIMELINE_VIEW_CACHE.delete(s.session_id);
      const cachedTv = cachedEntry.tv;
      if (cachedTv.errSig !== errSig) {
        cachedTv.errSig = errSig;
        const nodes = renderAlertNodes();
        if (nodes.length) cachedTv.alertSlot.replaceChildren(...nodes);
        else cachedTv.alertSlot.replaceChildren();
      }
      if (cachedTv.lineageSig !== lineageSig) {
        cachedTv.lineageSig = lineageSig;
        const lb = buildTimelineLineageBanner(s);
        if (lb) cachedTv.lineageSlot.replaceChildren(lb);
        else cachedTv.lineageSlot.replaceChildren();
      }
      if (cachedTv.historySig !== historySig) {
        cachedTv.historySig = historySig;
        const hb = buildHistoryBar(s, tr);
        if (hb) cachedTv.historySlot.replaceChildren(hb);
        else cachedTv.historySlot.replaceChildren();
      }
      if (cachedTv.messagesSig !== messagesSig) {
        cachedTv.messagesSig = messagesSig;
        reconcileTimelineChunks(cachedTv, s, tr);
      }
      if (cachedTv.optSig !== optSig) {
        cachedTv.optSig = optSig;
        const optCards = optSig ? renderOptimisticCards(s.session_id) : [];
        if (optCards.length) cachedTv.optimisticSlot.replaceChildren(...optCards);
        else cachedTv.optimisticSlot.replaceChildren();
      }
      if (cachedTv.streamSig !== streamSig) {
        patchDshStreamSlot(cachedTv, s, dshPreview, streamSig);
      }
      if (cachedTv.tailSig !== tailSig) {
        patchLiveTail(cachedTv, s, tailSrc.rawText, autoOpenTail, tailSig);
      }
      vp._tv = cachedTv;
      vp.dataset.sid = s.session_id;
      vp.dataset.mode = mode;
      vp.dataset.sig = fullSig;
      if (vp.className !== 'term-viewport') vp.className = 'term-viewport';
      vp.replaceChildren(cachedTv.root);
      if (timelineChunkResizeObserver) {
        for (const entry of cachedTv.chunkMap.values()) {
          if (entry.hydrated) timelineChunkResizeObserver.observe(entry.el);
        }
      }
      scheduleDeferredChunkHydration(cachedTv);
      if (UI.loadingEarlierSid === s.session_id) UI.loadingEarlierSid = null;
      if (forceBottom || cachedEntry.atBottom) {
        scrollViewportToBottom(vp);
      } else if (!isJumpActive()) {
        vp.scrollTop = cachedEntry.scrollTop;
      }
      syncScrollLatestBtn(vp);
      return;
    }

    const nextTv = createTimelineView(s.session_id);
    nextTv.errSig = errSig;
    const initAlerts = renderAlertNodes();
    if (initAlerts.length) nextTv.alertSlot.replaceChildren(...initAlerts);
    nextTv.lineageSig = lineageSig;
    const initLb = buildTimelineLineageBanner(s);
    if (initLb) nextTv.lineageSlot.replaceChildren(initLb);
    nextTv.historySig = historySig;
    const hb = buildHistoryBar(s, tr);
    if (hb) nextTv.historySlot.replaceChildren(hb);
    nextTv.messagesSig = messagesSig;
    reconcileTimelineChunks(nextTv, s, tr);
    nextTv.optSig = optSig;
    const initOptCards = optSig ? renderOptimisticCards(s.session_id) : [];
    if (initOptCards.length) nextTv.optimisticSlot.replaceChildren(...initOptCards);
    patchDshStreamSlot(nextTv, s, dshPreview, streamSig);
    patchLiveTail(nextTv, s, tailSrc.rawText, autoOpenTail, tailSig);
    vp._tv = nextTv;
    vp.dataset.sid = s.session_id;
    vp.dataset.mode = mode;
    vp.dataset.sig = fullSig;
    if (vp.className !== 'term-viewport') vp.className = 'term-viewport';
    vp.replaceChildren(nextTv.root);
    if (UI.loadingEarlierSid === s.session_id) UI.loadingEarlierSid = null;
    if (!isJumpActive() || forceBottom) scrollViewportToBottom(vp);
    syncScrollLatestBtn(vp);
    return;
  }

  // Non-transcript path: preserve outgoing TimelineView in LRU cache before replacing!
  if (vp._tv) {
    parkActiveTimelineView(vp);
    vp._tv = null;
  }
  if (mode === 'raw' && pane && pv?.state === 'ok') {
    maybeAutoFitDetachedPane(pane, pv);
  }
  const staleSig = pv?.staleErr ? hashStr(pv.staleErr) : '';
  const rawBusySig = mode === 'raw' ? `${UI.busy.has(`key:${s.session_id}`) ? 1 : 0}` : '';
  const nonTrTail = mode === 'reading' ? resolveLiveTailSource(s, tr, pv) : null;
  const nonTrDshPreview = nonTrTail
    ? extractDshStreamingPreview(s, tr, nonTrTail.rawText, nonTrTail.paneWidth)
    : null;
  const nonTrDshSig = nonTrDshPreview ? `${nonTrDshPreview.sig}:${s.model || ''}:${s.effort || ''}` : '';
  const nextSig = computeNonTranscriptSig(s, mode, pane, curPvMode, pv, tr, glyphSig, baseErrSig, optSig, nonTrDshSig, lang)
    + (rawBusySig ? `:${rawBusySig}` : '');
  if (sameView && vp.dataset.sig === nextSig && (mode !== 'raw' || !pane || !pv?.text?.trim() || vp._rv?.root?.isConnected)) {
    if (forceBottom) scrollViewportToBottom(vp);
    return;
  }

  const prevHeight = sameView ? vp.scrollHeight : 0;
  const wasLoading = sameView && Boolean(vp.dataset.sig?.includes(':loading:'));
  const prevTop = sameView ? vp.scrollTop : 0;
  const jumpingNonTr = isJumpActive();
  const atBottom = !jumpingNonTr && (!sameView || wasLoading || forceBottom || (prevHeight - prevTop - vp.clientHeight < 64));
  const expandingRaw = sameView && pane && UI.loadingEarlierPane === pane && mode === 'raw';

  if (mode === 'raw' && pane && pv?.text?.trim()) {
    let shell = vp._rv;
    const reuseShell = Boolean(sameView && shell && shell.sid === s.session_id && shell.pane === pane && shell.root.isConnected);
    if (!reuseShell) {
      shell = createRawShellView(s.session_id, pane);
      vp._rv = shell;
      const wantCls = 'term-viewport raw-mode';
      if (vp.className !== wantCls) vp.className = wantCls;
      vp.replaceChildren(shell.root);
    }
    const rawCls = `raw-shell stack-sm${UI.termWrap ? ' is-wrap' : ''}`;
    if (shell.root.className !== rawCls) shell.root.className = rawCls;

    const textSig = `${pv.hash}:${glyphSig}`;
    if (shell.textSig !== textSig) {
      shell.textSig = textSig;
      const cleanRaw = formatTerminalText(pv.text);
      shell.actualLines = cleanRaw ? cleanRaw.split('\n').length : 0;
      shell.termCols = estimateTerminalCols(cleanRaw, pv?.paneWidth);
      patchRawTerminalView(shell.rv, cleanRaw);
    } else if (pv?.paneWidth) {
      shell.termCols = pv.paneWidth;
    }

    const maxCap = UI.focusMode ? 1380 : 1280;
    const shellMaxPx = UI.termWrap
      ? maxCap
      : Math.min(maxCap, Math.max(700, Math.round(shell.termCols * measureTermCharWidth() + 92)));
    const wantMaxProp = `${shellMaxPx}px`;
    if (shell.root.style.getPropertyValue('--raw-shell-max') !== wantMaxProp) {
      shell.root.style.setProperty('--raw-shell-max', wantMaxProp);
    }

    if (shell.errSig !== baseErrSig) {
      shell.errSig = baseErrSig;
      const ab = sessionAlertBanner(s);
      if (ab) shell.alertSlot.replaceChildren(ab);
      else shell.alertSlot.replaceChildren();
    }
    const toolbarSig = `${pane}:${curPvMode}:${shell.actualLines}:${pv?.totalLines || 0}:${pv?.paneWidth || 0}:${pv?.paneHeight || 0}:${pv?.canResize === true ? 1 : 0}:${pv?.paginated ? 1 : 0}:${staleSig}:${glyphSig}:${UI.busy.has(`resize:${pane}`) ? 1 : 0}:${S.previews.get(pvKey)?.state === 'loading' ? 1 : 0}:${lang}`;
    if (shell.toolbarSig !== toolbarSig) {
      shell.toolbarSig = toolbarSig;
      shell.toolbarSlot.replaceChildren(buildRawToolbar(pane, curPvMode, shell.actualLines, pv));
    }
    if (shell.staleSig !== `${staleSig}:${pane}:${curPvMode}:${lang}`) {
      shell.staleSig = `${staleSig}:${pane}:${curPvMode}:${lang}`;
      const sb = pv?.staleErr
        ? buildStaleBanner(s, pv.staleErr, () => loadPreview(pane, { mode: curPvMode, silent: false }))
        : null;
      if (sb) shell.staleSlot.replaceChildren(sb);
      else shell.staleSlot.replaceChildren();
    }
    const olderSig = `${pane}:${pv?.state || ''}:${pv?.hasMore ? 1 : 0}:${pv?.nextBeforeLine || 0}:${UI.busy.has(`pvmore:${pane}`) ? 1 : 0}:${lang}`;
    if (shell.olderSig !== olderSig) {
      shell.olderSig = olderSig;
      const ob = buildRawOlderBar(pane, pv);
      if (ob) shell.olderSlot.replaceChildren(ob);
      else shell.olderSlot.replaceChildren();
    }
    const keybarSig = `${s.session_id}:${pane}:${s.state}:${UI.busy.has(`key:${s.session_id}`) ? 1 : 0}:${lang}`;
    if (shell.keybarSig !== keybarSig) {
      shell.keybarSig = keybarSig;
      const kb = buildRawKeybar(s);
      if (kb) shell.keybarSlot.replaceChildren(kb);
      else shell.keybarSlot.replaceChildren();
    }

    vp.dataset.sid = s.session_id;
    vp.dataset.mode = mode;
    vp.dataset.sig = nextSig;
    if (expandingRaw) {
      UI.loadingEarlierPane = null;
      vp.scrollTop = Math.max(0, prevTop + (vp.scrollHeight - prevHeight));
    } else if (jumpingNonTr && !forceBottom) {
      // Preserve active outline/search jump target.
    } else if (atBottom || forceBottom) {
      scrollViewportToBottom(vp);
    } else if (vp.scrollTop !== prevTop) {
      vp.scrollTop = prevTop;
    }
    syncScrollLatestBtn(vp);
    return;
  }

  vp._rv = null;
  const built = buildOutputBody(s);
  vp.dataset.sid = s.session_id;
  vp.dataset.mode = mode;
  vp.dataset.sig = nextSig;
  const wantCls = `term-viewport${mode === 'raw' ? ' raw-mode' : ''}`;
  if (vp.className !== wantCls) vp.className = wantCls;
  vp.replaceChildren(built.node);
  if (expandingRaw) {
    UI.loadingEarlierPane = null;
    vp.scrollTop = Math.max(0, prevTop + (vp.scrollHeight - prevHeight));
  } else if (jumpingNonTr && !forceBottom) {
    // Preserve active outline/search jump target.
  } else if (atBottom || forceBottom) {
    scrollViewportToBottom(vp);
  } else if (vp.scrollTop !== prevTop) {
    vp.scrollTop = prevTop;
  }
  syncScrollLatestBtn(vp);
}

export function scrollToTimelineElement(target, { align = 'start', flash = true, flashMs = 1250, activeUserIdx = null } = {}) {
  const vp = UI.wsShell?.vp || target?.closest?.('.term-viewport');
  if (!vp || !target || !target.isConnected) return false;

  cancelActiveJump();
  const token = ++jumpTokenSeq;
  UI.jumpLockUntil = Date.now() + 1400;

  const targetChunk = target.closest('.timeline-chunk');
  const prevChunk = targetChunk?.previousElementSibling?.classList?.contains('timeline-chunk')
    ? targetChunk.previousElementSibling
    : null;
  const jumpChunks = [targetChunk, prevChunk].filter(Boolean);
  for (const ch of jumpChunks) {
    ch.classList.add('is-jump-target');
    hydrateMathInElement(ch);
  }

  let rafId = 0;
  let timerId = 0;
  let flashTimerId = 0;
  let scrollendHandler = null;
  let disposed = false;
  let flashed = false;

  const onUserInterrupt = () => cancelActiveJump({ clearLock: true });
  const interruptEvents = ['wheel', 'touchstart', 'pointerdown'];
  for (const ev of interruptEvents) vp.addEventListener(ev, onUserInterrupt, { passive: true, once: true });

  const cleanup = () => {
    if (disposed) return;
    disposed = true;
    if (rafId) { cancelAnimationFrame(rafId); rafId = 0; }
    if (timerId) { clearTimeout(timerId); timerId = 0; }
    if (scrollendHandler) {
      vp.removeEventListener('scrollend', scrollendHandler);
      scrollendHandler = null;
    }
    for (const ev of interruptEvents) vp.removeEventListener(ev, onUserInterrupt);
    for (const ch of jumpChunks) ch.classList.remove('is-jump-target');
  };

  activeJump = { token, cleanup };

  const triggerFlash = () => {
    if (!flash || flashed || !target.isConnected) return;
    flashed = true;
    const reduced = window.matchMedia?.('(prefers-reduced-motion: reduce)')?.matches;
    if (!reduced && typeof target.animate === 'function') {
      target.animate([
        { boxShadow: '0 0 0 4px rgba(53,92,138,0.34)' },
        { boxShadow: '0 0 0 0 rgba(53,92,138,0)' },
      ], { duration: Math.min(flashMs, 1200), easing: 'ease-out' });
      return;
    }
    target.classList.remove('turn-flash');
    target.classList.add('turn-flash');
    flashTimerId = setTimeout(() => {
      flashTimerId = 0;
      target.classList.remove('turn-flash');
    }, flashMs);
  };

  const computeWantTop = () => {
    const z = windowZoomFactor();
    const vpRect = vp.getBoundingClientRect();
    const tRect = target.getBoundingClientRect();
    const isMob = window.innerWidth <= 768;
    const targetLogicalH = tRect.height / z;
    const pad = align === 'center'
      ? Math.max(20, Math.min(vp.clientHeight * 0.32, (vp.clientHeight - targetLogicalH) / 2))
      : (isMob ? 14 : 20);
    const raw = vp.scrollTop + (tRect.top - vpRect.top) / z - pad;
    const maxScroll = Math.max(0, vp.scrollHeight - vp.clientHeight);
    return Math.max(0, Math.min(maxScroll, raw));
  };

  const finishJump = () => {
    if (disposed || activeJump?.token !== token) return;
    triggerFlash();
    activeJump = null;
    cleanup();
    if (activeUserIdx != null && UI.wsShell?.rail) {
      setOutlineActive(UI.wsShell.rail, activeUserIdx);
    }
    UI.jumpLockUntil = Date.now() + 180;
    syncScrollLatestBtn(vp);
  };

  const startConvergence = () => {
    if (disposed || activeJump?.token !== token) return;
    const convStart = Date.now();
    let ticks = 0;
    let stableFrames = 0;
    const convergeStep = () => {
      if (disposed || activeJump?.token !== token || !vp.isConnected || !target.isConnected) {
        cancelActiveJump();
        return;
      }
      UI.jumpLockUntil = Date.now() + 400;
      const wantTop = computeWantTop();
      const err = wantTop - vp.scrollTop;
      ticks++;
      if (Math.abs(err) > 2) {
        vp.scrollTop = wantTop;
        stableFrames = 0;
      } else {
        stableFrames++;
      }
      if (stableFrames >= 2 || ticks >= 10 || (Date.now() - convStart) >= 450) {
        finishJump();
        return;
      }
      rafId = requestAnimationFrame(convergeStep);
    };
    rafId = requestAnimationFrame(convergeStep);
  };

  const initialWantTop = computeWantTop();
  const initialDist = Math.abs(initialWantTop - vp.scrollTop);
  const longDistThreshold = Math.max(800, vp.clientHeight * 2.2);

  if (initialDist <= 2) {
    startConvergence();
  } else if (initialDist > longDistThreshold) {
    vp.scrollTop = initialWantTop;
    startConvergence();
  } else {
    let smoothDone = false;
    const enterConverge = () => {
      if (smoothDone || disposed || activeJump?.token !== token) return;
      smoothDone = true;
      if (timerId) { clearTimeout(timerId); timerId = 0; }
      if (rafId) { cancelAnimationFrame(rafId); rafId = 0; }
      if (scrollendHandler) {
        vp.removeEventListener('scrollend', scrollendHandler);
        scrollendHandler = null;
      }
      startConvergence();
    };
    scrollendHandler = () => enterConverge();
    vp.addEventListener('scrollend', scrollendHandler, { passive: true, once: true });
    vp.scrollTo({ top: initialWantTop, behavior: 'smooth' });
    timerId = setTimeout(enterConverge, 600);
    let lastTop = vp.scrollTop;
    let stillFrames = 0;
    const animStart = Date.now();
    const watchSmooth = () => {
      if (smoothDone || disposed || activeJump?.token !== token) return;
      UI.jumpLockUntil = Date.now() + 500;
      const curTop = vp.scrollTop;
      if (Date.now() - animStart > 100 && Math.abs(curTop - lastTop) < 0.5) {
        stillFrames++;
        if (stillFrames >= 2) {
          enterConverge();
          return;
        }
      } else {
        stillFrames = 0;
      }
      lastTop = curTop;
      rafId = requestAnimationFrame(watchSmooth);
    };
    rafId = requestAnimationFrame(watchSmooth);
  }
  return true;
}

export async function jumpToPrompt(userIdx) {
  const numIdx = Number(userIdx);
  UI.jumpLockUntil = Date.now() + 1800;
  if (UI.outputMode !== 'reading') {
    UI.outputMode = 'reading';
    APP.rerender();
  }
  if (UI.wsShell?.rail) setOutlineActive(UI.wsShell.rail, numIdx);
  else {
    for (const it of document.querySelectorAll('.outline-item[data-turn-idx]')) {
      it.classList.toggle('active', it.dataset.turnIdx === String(numIdx));
    }
  }
  const s = currentSession();
  if (s) {
    const tr = S.transcripts.get(s.session_id);
    const hit = collectUserPrompts(s).find((p) => p.idx === numIdx);
    if (hit && Number.isFinite(hit.seq) && tr?.state === 'ok' && tr.hasMore && hit.seq < (tr.startSeq || 0)) {
      const gap = (tr.startSeq || 0) - hit.seq;
      try {
        if (gap <= 360) {
          await loadEarlierTranscript(s.session_id, gap + 20);
        } else {
          await loadAllTranscript(s.session_id);
        }
      } catch { /* fallback to best-effort DOM locate */ }
      UI.jumpLockUntil = Date.now() + 1600;
    }
  }
  const tryLocate = (attempt = 0) => {
    const vp = UI.wsShell?.vp;
    if (vp?._tv?.chunkOrder?.length) {
      const order = vp._tv.chunkOrder;
      for (let i = 0; i < order.length; i++) {
        const entry = vp._tv.chunkMap.get(order[i]);
        if (entry && entry.userTurnIdxs?.includes(numIdx)) {
          if (i > 0) hydrateChunkNow(vp._tv.chunkMap.get(order[i - 1]));
          hydrateChunkNow(entry);
          break;
        }
      }
    }
    const scope = vp || document;
    const target = scope.querySelector(`#turn-u-${numIdx}`) || document.getElementById(`turn-u-${numIdx}`);
    if (target && target.isConnected) {
      scrollToTimelineElement(target, { align: 'start', flash: true, activeUserIdx: numIdx });
      return;
    }
    if (attempt < 6) {
      requestAnimationFrame(() => tryLocate(attempt + 1));
    }
  };
  requestAnimationFrame(() => tryLocate(0));
}

function setOutlineCollapsed(val) {
  UI.outlineCollapsed = !!val;
  try { localStorage.setItem(OUTLINE_COLLAPSED_KEY, val ? '1' : '0'); } catch { /* ignore */ }
  APP.rerender();
}

function createOutlineRailShell() {
  const docsSlot = h('div', { class: 'linked-docs-rail-slot' });
  const titleEl = span('outline-title', '');
  const headCollapseSlot = h('span', { class: 'outline-head-collapse-slot' });
  const filterInp = field('', {
    class: 'inp sm',
    type: 'search',
    placeholder: L('过滤提问…', 'Filter prompts…'),
    autocomplete: 'off',
  });
  const listEl = h('div', { class: 'outline-list' });
  const railEl = h('aside', { class: 'outline-rail', 'aria-label': L('提问目录', 'Prompt Outline') },
    docsSlot,
    h('div', { class: 'outline-head' },
      h('div', { class: 'outline-head-row' }, titleEl, headCollapseSlot),
      filterInp),
    listEl);

  const itemByIdx = new Map();
  railEl._itemByIdx = itemByIdx;
  railEl._activeIdx = '';
  railEl._docsSlot = docsSlot;
  railEl._titleEl = titleEl;
  railEl._headCollapseSlot = headCollapseSlot;
  railEl._filterInp = filterInp;
  railEl._listEl = listEl;
  railEl._sid = '';
  railEl._fk = '';
  railEl._docsKey = '';
  railEl._listSig = '';

  const renderList = () => {
    const st = railEl._renderState;
    if (!st) return;
    const { s, prompts, promptsSig, lang } = st;
    const rawQ = railEl._fk ? draft(railEl._fk) : '';
    const q = rawQ.trim().toLowerCase();
    railEl._listSig = `${s.session_id}|${promptsSig}|${rawQ}|${lang}`;
    const filtered = q ? prompts.filter((p) => p.text.toLowerCase().includes(q) || `#${p.idx}`.includes(q)) : prompts;
    const prevScroll = listEl.scrollTop;
    const prevActive = railEl._activeIdx;
    itemByIdx.clear();
    if (!filtered.length) {
      listEl.replaceChildren(h('div', { class: 'muted', style: 'padding:12px;font-size:12px;text-align:center' }, L('无匹配提问', 'No matching prompts')));
      railEl._activeIdx = '';
      return;
    }
    const lastIdx = String(filtered[filtered.length - 1].idx);
    const keepActive = prevActive && filtered.some((p) => String(p.idx) === prevActive)
      ? prevActive
      : lastIdx;
    const frag = document.createDocumentFragment();
    for (let i = 0; i < filtered.length; i++) {
      const p = filtered[i];
      const idxStr = String(p.idx);
      const itemEl = h('button', {
        type: 'button',
        class: `outline-item${idxStr === keepActive ? ' active' : ''}`,
        'data-turn-idx': idxStr,
        onclick: () => jumpToPrompt(p.idx),
      },
      h('div', { class: 'outline-item-top' },
        span('outline-item-idx', `#${p.idx}`),
        p.ts_ms ? span('tabular outline-item-ts', clock(p.ts_ms)) : null),
      h('div', { class: 'outline-item-text' }, p.text));
      const rwBtn = h('button', {
        type: 'button',
        class: 'outline-rewind-btn',
        title: L(`回溯到此轮 (#${p.idx})`, `Rewind to Turn #${p.idx}`),
        'aria-label': L(`回溯到第 #${p.idx} 轮`, `Rewind to turn #${p.idx}`),
        onclick: (e) => {
          e.stopPropagation();
          APP.openRewindModal(s.session_id, p.idx);
        },
      }, rewindHistoryIcon(12));
      const wrapEl = h('div', { class: 'outline-item-wrap' }, itemEl, rwBtn);
      itemByIdx.set(idxStr, itemEl);
      frag.appendChild(wrapEl);
    }
    listEl.replaceChildren(frag);
    if (prevScroll) listEl.scrollTop = prevScroll;
    railEl._activeIdx = keepActive;
  };

  railEl._renderList = renderList;
  filterInp.addEventListener('input', () => {
    if (railEl._fk) UI.drafts.set(railEl._fk, filterInp.value);
    renderList();
  });
  return railEl;
}

function patchOutlineRail(rail, s, prompts, linkedDocs, docsSig, promptsSig, railExpanded, lang) {
  const sid = s.session_id;
  const fk = `pjump:${sid}`;
  const isExpanded = Boolean(railExpanded);
  const railDocs = Array.isArray(linkedDocs) ? linkedDocs : [];

  rail.setAttribute('aria-label', L('提问目录', 'Prompt Outline'));
  rail.dataset.cnt = String(prompts.length);

  if (rail._sid !== sid) {
    rail._sid = sid;
    rail._fk = fk;
    rail._activeIdx = '';
    rail._filterInp.dataset.draft = fk;
    rail._filterInp.value = draft(fk);
  }
  const wantPh = L('过滤提问…', 'Filter prompts…');
  if (rail._filterInp.placeholder !== wantPh) rail._filterInp.placeholder = wantPh;
  rail._filterInp.classList.toggle('ws-hidden', prompts.length <= 6);

  const wantTitle = L(`提问目录 · ${prompts.length}`, `Prompts · ${prompts.length}`);
  if (rail._titleEl.textContent !== wantTitle) rail._titleEl.textContent = wantTitle;

  const docsKey = `${sid}|${docsSig}|${isExpanded ? 1 : 0}|${lang}`;
  if (rail._docsKey !== docsKey) {
    rail._docsKey = docsKey;
    const buildCollapseBtn = () => btn('»', {
      cls: 'ghost xs outline-collapse-btn',
      'aria-label': railDocs.length ? L('收起右侧栏', 'Collapse right panel') : L('收起提问目录', 'Collapse outline'),
      title: railDocs.length ? L('收起右侧栏（关联文档与提问目录）', 'Collapse right panel (docs & outline)') : L('收起提问目录', 'Collapse outline'),
      onclick: () => setOutlineCollapsed(true),
    });
    if (railDocs.length) {
      const shownDocs = isExpanded ? railDocs : railDocs.slice(0, 3);
      const moreDocsBtn = railDocs.length > 3
        ? btn(isExpanded ? L('精简', 'Less') : L(`+${railDocs.length - 3}`, `+${railDocs.length - 3}`), {
          cls: 'ghost xs docs-rail-more-btn',
          title: isExpanded ? L('只看最近 3 个文档', 'Show latest 3 docs') : L(`展开全部 ${railDocs.length} 个文档`, `Show all ${railDocs.length} docs`),
          onclick: () => {
            if (docsRailExpanded.has(sid)) docsRailExpanded.delete(sid);
            else docsRailExpanded.add(sid);
            if (UI.wsShell) syncOutlineRail(UI.wsShell, s, UI.outputMode);
          },
        })
        : null;
      rail._docsSlot.replaceChildren(
        h('div', { class: 'linked-docs-rail-sec', 'data-cnt': String(railDocs.length) },
          h('div', { class: 'linked-docs-rail-head' },
            h('span', { class: 'linked-docs-rail-label' },
              docsStackIconSvg(13),
              span('linked-docs-rail-title', L(`关联文档 · ${railDocs.length}`, `Linked Docs · ${railDocs.length}`))),
            h('span', { class: 'linked-docs-rail-acts' }, moreDocsBtn, buildCollapseBtn())),
          h('div', { class: 'linked-docs-rail-list' }, ...shownDocs.map((d) => renderLinkedDocRow(d, { variant: 'rail' })))),
      );
      rail._headCollapseSlot.replaceChildren();
    } else {
      rail._docsSlot.replaceChildren();
      rail._headCollapseSlot.replaceChildren(buildCollapseBtn());
    }
  }

  rail._renderState = { s, prompts, promptsSig, lang };
  const listSig = `${sid}|${promptsSig}|${draft(fk)}|${lang}`;
  if (rail._listSig !== listSig) {
    rail._renderList();
  }
}

function reconcileKeyed(container, desiredNodes) {
  for (let i = 0; i < desiredNodes.length; i++) {
    const node = desiredNodes[i];
    const cur = container.childNodes[i];
    if (cur !== node) container.insertBefore(node, cur || null);
  }
  while (container.childNodes.length > desiredNodes.length) {
    container.lastChild.remove();
  }
}

function patchRttBadgeEl(el, lat) {
  if (!lat?.show || typeof lat.rttMs !== 'number' || !Number.isFinite(lat.rttMs) || lat.rttMs < 0) {
    el.classList.add('ws-hidden');
    return;
  }
  const label = fmtRtt(lat.rttMs);
  if (!label) {
    el.classList.add('ws-hidden');
    return;
  }
  const title = lat.title || L(`往返延迟 ${label}`, `Round-trip latency ${label}`);
  const wantCls = `tag mono rtt-pill rtt-${rttTone(lat.rttMs)}`;
  if (el.className !== wantCls) el.className = wantCls;
  if (el.title !== title) el.title = title;
  if (el.textContent !== label) el.textContent = label;
}

function reconcileSidebarSubItem(W, c, curId, lang, seenSubIds) {
  seenSubIds.add(c.session_id);
  let entry = W.sideSubMap.get(c.session_id);
  if (!entry) {
    const dotEl = h('i', { class: 'dot' });
    const nameEl = h('span', { class: 'trunc grow' });
    const stateEl = h('span', { class: 'dim', style: 'font-size:11px' });
    const btnEl = h('button', {
      type: 'button',
      class: 'ws-sub-item',
      onpointerenter: (e) => scheduleHoverPrefetch(entry.sess, e),
      onpointerleave: () => cancelHoverPrefetch(entry.sess?.session_id),
      onclick: () => { cancelHoverPrefetch(); APP.openSession(entry.sess.session_id); },
    }, dotEl, nameEl, stateEl);
    entry = { btnEl, dotEl, nameEl, stateEl, sess: c, sig: '' };
    W.sideSubMap.set(c.session_id, entry);
  }
  entry.sess = c;
  const sel = curId === c.session_id;
  const nameTxt = subagentDisplayName(c);
  const stTxt = stateText(c.state);
  const sig = `${lang}|${c.state}|${sel ? 1 : 0}|${nameTxt}`;
  if (entry.sig === sig) return entry.btnEl;
  entry.sig = sig;
  const wantCls = `ws-sub-item${sel ? ' sel' : ''}`;
  if (entry.btnEl.className !== wantCls) entry.btnEl.className = wantCls;
  const wantDotCls = `dot dot-${c.state}`;
  if (entry.dotEl.className !== wantDotCls) entry.dotEl.className = wantDotCls;
  if (entry.dotEl.title !== stTxt) entry.dotEl.title = stTxt;
  if (entry.nameEl.textContent !== nameTxt) entry.nameEl.textContent = nameTxt;
  if (entry.stateEl.textContent !== stTxt) entry.stateEl.textContent = stTxt;
  return entry.btnEl;
}

function createSidebarItemEntry(W, s) {
  const dotEl = h('i', { class: 'dot' });
  const agentEl = agentTag(s.agent);
  const targetEl = h('span', { class: 'ws-item-target grow' });
  const paneEl = h('span', { class: 'tag host-pfx ws-hidden' });
  const topRow = h('div', { class: 'ws-item-top' }, dotEl, agentEl, targetEl, paneEl);

  const subMetaEl = h('span', { class: 'trunc grow' });
  const computeTagEl = span('tag soft-compute ws-hidden', '');
  const suspTagEl = span('tag soft-suspended ws-hidden', L('已休眠', 'Suspended'));
  const autoTagEl = span('tag soft-auto ws-hidden', L('自动', 'Auto'));
  const muxTagEl = span('tag mux-zj ws-hidden', 'zellij');
  const legacyTagEl = span('tag legacy ws-hidden', L('tmux 发现', 'tmux discovered'));
  const subCntTagEl = span('tag tabular ws-item-subcnt ws-hidden', '');
  const subRow = h('div', { class: 'ws-item-sub' }, subMetaEl, computeTagEl, suspTagEl, autoTagEl, muxTagEl, legacyTagEl, subCntTagEl);

  const modelEl = h('div', { class: 'ws-item-model ws-hidden' });

  const ctxTxtEl = document.createTextNode('');
  const ctxFillEl = h('i');
  const ctxBarEl = h('span', { class: 'm-bar sm' }, ctxFillEl);
  const ctxPillEl = h('span', { class: 'row-nowrap ws-hidden', style: 'gap:5px' }, ctxTxtEl, ctxBarEl);
  const tpsEl = span('muted ws-hidden', '');
  const ttftEl = h('span', { class: 'ws-item-ttft ws-hidden' });
  const metricsEl = h('div', { class: 'ws-item-metrics ws-hidden' }, ctxPillEl, tpsEl, ttftEl);

  const msgEl = h('div', { class: 'ws-item-msg ws-hidden' });

  let entry = null;
  const openSessionInNewTab = (sid) => {
    if (!sid) return;
    window.open(workspaceHash(sid, true), '_blank', 'noopener');
  };
  const cardBtn = h('button', {
    type: 'button',
    class: 'ws-item',
    'data-sid': s.session_id,
    onpointerenter: (e) => scheduleHoverPrefetch(entry.sess, e),
    onpointerleave: () => cancelHoverPrefetch(entry.sess?.session_id),
    onclick: (e) => {
      cancelHoverPrefetch();
      if (e.metaKey || e.ctrlKey) {
        e.preventDefault();
        openSessionInNewTab(entry.sess.session_id);
        return;
      }
      APP.openSession(entry.sess.session_id);
    },
    onauxclick: (e) => {
      if (e.button === 1) {
        e.preventDefault();
        cancelHoverPrefetch();
        openSessionInNewTab(entry.sess.session_id);
      }
    },
  }, topRow, subRow, modelEl, metricsEl, msgEl);

  const rolloverBtn = h('button', {
    type: 'button',
    class: 'ws-item-rollover ws-hidden',
    'data-rollover-sid': s.session_id,
    onclick: (e) => {
      e.stopPropagation();
      APP.openRolloverModal(entry.sess.session_id);
    },
  }, span('ws-item-rollover-ico', '⇄'));

  const newTabBtn = h('a', {
    class: 'ws-item-newtab',
    href: workspaceHash(s.session_id, true),
    target: '_blank',
    rel: 'noopener',
    'data-newtab-sid': s.session_id,
    onclick: (e) => {
      e.stopPropagation();
    },
  }, openNewTabIcon(12));

  const closeBtn = h('button', {
    type: 'button',
    class: 'ws-item-close ws-hidden',
    'data-close-sid': s.session_id,
    onclick: (e) => {
      e.stopPropagation();
      openCloseSessionModal(entry.sess.session_id);
    },
  }, closeCrossIcon());

  const actionsEl = h('div', { class: 'ws-item-actions' }, rolloverBtn, newTabBtn, closeBtn);
  const wrapEl = h('div', { class: 'ws-item-wrap' }, cardBtn, actionsEl);

  const subToggleBtn = h('button', {
    type: 'button',
    class: 'ws-sub-toggle',
    onclick: () => {
      const subOpenKey = `subs:${entry.sess.session_id}`;
      if (UI.open.has(subOpenKey)) UI.open.delete(subOpenKey);
      else UI.open.add(subOpenKey);
      APP.rerender();
    },
  });
  const subListEl = h('div', { class: 'stack-xs ws-hidden', style: 'gap:2px' });
  const subWrapEl = h('div', { class: 'ws-sub-wrap ws-hidden' }, subToggleBtn, subListEl);
  const rootEl = h('div', { class: 'stack-xs ws-item-entry', style: 'gap:2px' }, wrapEl, subWrapEl);

  entry = {
    rootEl,
    wrapEl,
    cardBtn,
    actionsEl,
    rolloverBtn,
    newTabBtn,
    closeBtn,
    dotEl,
    agentEl,
    targetEl,
    paneEl,
    subMetaEl,
    computeTagEl,
    suspTagEl,
    autoTagEl,
    muxTagEl,
    legacyTagEl,
    subCntTagEl,
    modelEl,
    metricsEl,
    ctxPillEl,
    ctxTxtEl,
    ctxBarEl,
    ctxFillEl,
    tpsEl,
    ttftEl,
    msgEl,
    subWrapEl,
    subToggleBtn,
    subListEl,
    sess: s,
    cardSig: '',
    subSig: '',
  };
  return entry;
}

function reconcileSidebarItem(W, s, group, splitWindowKeys, curId, lang, seenItemIds, seenSubIds) {
  seenItemIds.add(s.session_id);
  let entry = W.sideItemMap.get(s.session_id);
  if (!entry) {
    entry = createSidebarItemEntry(W, s);
    W.sideItemMap.set(s.session_id, entry);
  }
  entry.sess = s;

  const sel = curId === s.session_id;
  const subOpenKey = `subs:${s.session_id}`;
  const subsOpenFlag = UI.open.has(subOpenKey);
  const hostNameVal = S.hosts.get(hostOf(s))?.display_name || '';
  const showEndedVal = Boolean(UI.showEnded);
  const autoIdsRef = S.autoSpawnedIds;
  const unreadKind = s.state === 'idle' ? sessionUnreadAttentionKind(s.session_id) : '';

  if (
    entry.cardSig
    && entry.lastSessRef === s
    && entry.lastSessionsRev === S.sessionsRev
    && entry.lastSel === sel
    && entry.lastLang === lang
    && entry.lastGroup === (group || '')
    && entry.lastSubsOpenFlag === subsOpenFlag
    && entry.lastCurId === curId
    && entry.lastShowEnded === showEndedVal
    && entry.lastAutoIdsRef === autoIdsRef
    && entry.lastUnreadKind === unreadKind
    && entry.lastHostName === hostNameVal
    && entry.lastSyncRef === S.sync
    && entry.lastSplitWindowKeysRef === splitWindowKeys
  ) {
    const cachedSubs = entry.lastSubs;
    if (cachedSubs && cachedSubs.length && entry.lastSubsOpen) {
      for (let i = 0; i < cachedSubs.length; i++) seenSubIds.add(cachedSubs[i].session_id);
    }
    return entry.rootEl;
  }

  const subs = visibleSubagentsOf(s.session_id);
  const childSelId = subs.length ? (subs.find((c) => c.session_id === curId)?.session_id || '') : '';
  const childSelected = Boolean(childSelId);
  const subsOpen = childSelected || subsOpenFlag;
  const hasLivePane = Boolean(String(s.pane || '').trim());
  const isPaneLessSuspended = Boolean(s && !s.is_subagent && s.state === 'suspended' && !hasLivePane);
  const closable = canCloseSessionWindow(s) || isPaneLessSuspended;
  const isSplit = Boolean(hasLivePane && canCloseSessionWindow(s) && splitWindowKeys && splitWindowKeys.has(windowGroupKeyOf(s)));
  const isAutoSpawned = isAutoSpawnedSession(s);

  entry.lastSessRef = s;
  entry.lastSessionsRev = S.sessionsRev;
  entry.lastSel = sel;
  entry.lastLang = lang;
  entry.lastGroup = group || '';
  entry.lastIsSplit = isSplit;
  entry.lastSubs = subs;
  entry.lastSubsOpen = subsOpen;
  entry.lastSubsOpenFlag = subsOpenFlag;
  entry.lastCurId = curId;
  entry.lastChildSelId = childSelId;
  entry.lastShowEnded = showEndedVal;
  entry.lastAutoIdsRef = autoIdsRef;
  entry.lastUnreadKind = unreadKind;
  entry.lastAutoSpawned = isAutoSpawned;
  entry.lastHostName = hostNameVal;
  entry.lastSyncRef = S.sync;
  entry.lastSplitWindowKeysRef = splitWindowKeys;

  const subCount = subs.length || s.subagent_count || 0;
  const pctVal = ctxPctOf(s.metrics);
  const tpsVal = tpsOf(s.metrics);
  const ttftVal = ttftOf(s.metrics);
  const mux = muxKindOf(s);
  const grp = sessionDisplayGrouping(s);
  const showComputeBadge = grp.isWorkspaceBound && grp.displayHostId !== grp.computeHostId;
  const computeHostLabel = showComputeBadge ? hostDisplayName(grp.computeHostId, s) : '';
  const syncBadgeState = grp.sync
    ? `${grp.sync.status || ''}:${grp.sync.paused ? 1 : 0}:${grp.sync.paused_by_suspend ? 1 : 0}:${grp.sync.conflicts_count || 0}:${grp.sync.local_path || ''}`
    : '';

  const cardSig = `${lang}|${group || ''}|${s.state}|${unreadKind}|${s.rollover_to || ''}|${sel ? 1 : 0}|${s.agent}|${s.tmux_label || ''}|${s.tmux_target || ''}|${s.git_root || ''}|${s.cwd || ''}|${s.pane || ''}|${s.model || ''}|${s.effort || ''}|${mux}|${isAutoSpawned ? 1 : 0}|${s.discovered_only ? 1 : 0}|${subCount}|${subs.length}|${subsOpen ? 1 : 0}|${closable ? 1 : 0}|${isSplit ? 1 : 0}|${pctVal ?? ''}|${tpsVal ?? ''}|${ttftVal ?? ''}|${s.metrics?.avg_ttft_ms ?? ''}|${computeHostLabel}|${syncBadgeState}|${hashStr(s.last_message || '')}`;
  if (entry.cardSig !== cardSig) {
    entry.cardSig = cardSig;
    const fullTitle = s.tmux_label || s.tmux_target || base(s.git_root || s.cwd);
    const primaryTitle = sidebarWindowTitle(s, group);
    const fullSubMeta = s.tmux_label && s.tmux_target ? s.tmux_target : base(s.git_root || s.cwd);
    const subMeta = sidebarSubMeta(s, group);
    const meLabel = modelEffortLabel(s.model, s.effort);
    const paneBadge = paneDisplayId(s);
    const cardPaneBadge = shortPaneId(s);
    const tone = ctxTone(pctVal);

    const wantWrapCls = `ws-item-wrap${closable ? ' has-close' : ''}${sel ? ' is-sel' : ''}${subs.length ? ' has-sub-row' : ''}`;
    if (entry.wrapEl.className !== wantWrapCls) entry.wrapEl.className = wantWrapCls;
    const wantCardCls = `ws-item${sel ? ' sel' : ''}${s.state === 'suspended' ? ' is-suspended' : ''}`;
    if (entry.cardBtn.className !== wantCardCls) entry.cardBtn.className = wantCardCls;

    const wantDotCls = `dot dot-${unreadKind || s.state}`;
    const wantDotTip = unreadKind === 'feishu_unread'
      ? L('飞书推送未读', 'Unread on Feishu')
      : (unreadKind === 'turn_unread'
        ? L('新回复待阅', 'Unread reply')
        : stateText(s.state));
    if (entry.dotEl.className !== wantDotCls) entry.dotEl.className = wantDotCls;
    if (entry.dotEl.title !== wantDotTip) entry.dotEl.title = wantDotTip;

    const effAg = sessionAgentId(s);
    const wantAgCls = `tag a-${s.custom_agent ? 'custom' : (s.agent || 'x')}`;
    const wantAgTxt = s.custom_agent ? (customAgentSpec(effAg)?.display_name || effAg) : (s.agent || '?');
    if (entry.agentEl.className !== wantAgCls) entry.agentEl.className = wantAgCls;
    if (entry.agentEl.textContent !== wantAgTxt) entry.agentEl.textContent = wantAgTxt;

    if (entry.targetEl.title !== fullTitle) entry.targetEl.title = fullTitle;
    if (entry.targetEl.textContent !== primaryTitle) entry.targetEl.textContent = primaryTitle;

    if (cardPaneBadge) {
      entry.paneEl.classList.remove('ws-hidden');
      const pTip = paneBadge || cardPaneBadge;
      if (entry.paneEl.title !== pTip) entry.paneEl.title = pTip;
      if (entry.paneEl.textContent !== cardPaneBadge) entry.paneEl.textContent = cardPaneBadge;
    } else {
      entry.paneEl.classList.add('ws-hidden');
    }

    if (entry.subMetaEl.title !== fullSubMeta) entry.subMetaEl.title = fullSubMeta;
    if (entry.subMetaEl.textContent !== subMeta) entry.subMetaEl.textContent = subMeta;
    entry.computeTagEl.classList.toggle('ws-hidden', !showComputeBadge);
    if (showComputeBadge) {
      const compTxt = `⚡ ${computeHostLabel}`;
      const compTip = grp.sync
        ? L(
          `算力运行在 ${computeHostLabel} · 本机 ${grp.sync.local_path} ↔ 远端 ${grp.sync.remote_path}`,
          `Running on ${computeHostLabel} · synced ${grp.sync.local_path} ↔ ${grp.sync.remote_path}`,
        )
        : L(`算力运行在 ${computeHostLabel}`, `Running on ${computeHostLabel}`);
      let compTone = '';
      if (grp.sync?.status === 'conflict' || (grp.sync?.conflicts_count || 0) > 0 || grp.sync?.status === 'error') {
        compTone = ' is-err';
      } else if (grp.sync?.paused || grp.sync?.paused_by_suspend) {
        compTone = ' is-paused';
      }
      const wantCompCls = `tag soft-compute${compTone}`;
      if (entry.computeTagEl.className !== wantCompCls) entry.computeTagEl.className = wantCompCls;
      if (entry.computeTagEl.textContent !== compTxt) entry.computeTagEl.textContent = compTxt;
      if (entry.computeTagEl.title !== compTip) entry.computeTagEl.title = compTip;
    }
    const isRolledOverSusp = s.state === 'suspended' && Boolean(s.rollover_to);
    entry.suspTagEl.classList.toggle('ws-hidden', s.state !== 'suspended');
    if (s.state === 'suspended') {
      const wantSuspCls = isRolledOverSusp ? 'tag soft-rolled-over' : 'tag soft-suspended';
      if (entry.suspTagEl.className !== wantSuspCls) entry.suspTagEl.className = wantSuspCls;
      const suspTxt = isRolledOverSusp ? L('已接力', 'Rolled over') : L('已休眠', 'Suspended');
      if (entry.suspTagEl.textContent !== suspTxt) entry.suspTagEl.textContent = suspTxt;
    }
    entry.autoTagEl.classList.toggle('ws-hidden', !isAutoSpawned);
    if (isAutoSpawned) {
      const autoTxt = L('自动', 'Auto');
      const autoTip = L('由 Agent/流水线自动开启，受闲置自动休眠与数量上限管控', 'Auto-spawned by agent/pipeline; governed by idle suspend & cap policy');
      if (entry.autoTagEl.textContent !== autoTxt) entry.autoTagEl.textContent = autoTxt;
      if (entry.autoTagEl.title !== autoTip) entry.autoTagEl.title = autoTip;
    }
    entry.muxTagEl.classList.toggle('ws-hidden', mux !== 'zellij');
    const showLegacy = Boolean(s.discovered_only && mux !== 'zellij');
    entry.legacyTagEl.classList.toggle('ws-hidden', !showLegacy);
    const legTxt = (s.agent === 'dsh' && !s.pane)
      ? L('桌面历史', 'Desktop history')
      : L('tmux 发现', 'tmux discovered');
    if (showLegacy && entry.legacyTagEl.textContent !== legTxt) entry.legacyTagEl.textContent = legTxt;
    entry.subCntTagEl.classList.toggle('ws-hidden', !subCount);
    if (subCount) {
      const subCntTxt = L(`${subCount} 子会话`, `${subCount} subagents`);
      if (entry.subCntTagEl.textContent !== subCntTxt) entry.subCntTagEl.textContent = subCntTxt;
    }

    if (meLabel) {
      entry.modelEl.classList.remove('ws-hidden');
      if (entry.modelEl.title !== meLabel) entry.modelEl.title = meLabel;
      if (entry.modelEl.textContent !== meLabel) entry.modelEl.textContent = meLabel;
    } else {
      entry.modelEl.classList.add('ws-hidden');
    }

    const hasAnyMetric = pctVal != null || tpsVal != null || ttftVal != null;
    entry.metricsEl.classList.toggle('ws-hidden', !hasAnyMetric);
    if (hasAnyMetric) {
      if (pctVal != null) {
        const wantCtxCls = `row-nowrap${tone === 'high' ? ' ws-tel-high' : tone === 'warn' ? ' ws-tel-warn' : ''}`;
        if (entry.ctxPillEl.className !== wantCtxCls) entry.ctxPillEl.className = wantCtxCls;
        const wantCtxTxt = `CTX ${Math.round(pctVal)}%`;
        if (entry.ctxTxtEl.nodeValue !== wantCtxTxt) entry.ctxTxtEl.nodeValue = wantCtxTxt;
        const wantBarCls = `m-bar sm${tone !== 'ok' ? ` m-${tone}` : ''}`;
        if (entry.ctxBarEl.className !== wantBarCls) entry.ctxBarEl.className = wantBarCls;
        const w = `${Math.max(0, Math.min(100, pctVal)).toFixed(1)}%`;
        if (entry.ctxFillEl.style.width !== w) entry.ctxFillEl.style.width = w;
      } else {
        entry.ctxPillEl.classList.add('ws-hidden');
      }
      if (tpsVal != null) {
        entry.tpsEl.classList.remove('ws-hidden');
        const tpsTxt = `${tpsVal.toFixed(1)} tok/s`;
        if (entry.tpsEl.textContent !== tpsTxt) entry.tpsEl.textContent = tpsTxt;
      } else {
        entry.tpsEl.classList.add('ws-hidden');
      }
      if (ttftVal != null) {
        const ttTone = ttftTone(ttftVal);
        const wantTtCls = `ws-item-ttft${ttTone === 'fast' ? ' ttft-fast' : ttTone === 'slow' ? ' ttft-slow' : ' muted'}`;
        if (entry.ttftEl.className !== wantTtCls) entry.ttftEl.className = wantTtCls;
        const ttTip = isFin(s.metrics?.avg_ttft_ms) && s.metrics.avg_ttft_ms > 0
          ? L(`最近首字 ${fmtMs(ttftVal)} · 平均 ${fmtMs(s.metrics.avg_ttft_ms)}`, `Latest TTFT ${fmtMs(ttftVal)} · Avg ${fmtMs(s.metrics.avg_ttft_ms)}`)
          : L(`最近首字延迟 ${fmtMs(ttftVal)}`, `Latest TTFT ${fmtMs(ttftVal)}`);
        if (entry.ttftEl.title !== ttTip) entry.ttftEl.title = ttTip;
        const ttTxt = L(`首字 ${fmtMs(ttftVal)}`, `TTFT ${fmtMs(ttftVal)}`);
        if (entry.ttftEl.textContent !== ttTxt) entry.ttftEl.textContent = ttTxt;
      } else {
        entry.ttftEl.classList.add('ws-hidden');
      }
    }

    if (s.last_message) {
      entry.msgEl.classList.remove('ws-hidden');
      if (entry.msgEl.textContent !== s.last_message) entry.msgEl.textContent = s.last_message;
    } else {
      entry.msgEl.classList.add('ws-hidden');
    }

    const canRoll = canRolloverSession(s);
    entry.rolloverBtn.classList.toggle('ws-hidden', !canRoll);
    if (canRoll) {
      const rollTip = L(
        `接力新开 ${sessionLabel(s)}：提炼上下文并在干净的新会话中继续`,
        `Rollover ${sessionLabel(s)}: distill context into a clean new session`,
      );
      if (entry.rolloverBtn.title !== rollTip) {
        entry.rolloverBtn.title = rollTip;
        entry.rolloverBtn.setAttribute('aria-label', rollTip);
      }
    }

    const newTabHref = workspaceHash(s.session_id, true);
    if (entry.newTabBtn.getAttribute('href') !== newTabHref) {
      entry.newTabBtn.setAttribute('href', newTabHref);
    }
    const newTabTip = L(
      `在新标签页打开 ${sessionLabel(s)}（专注模式 · 也可 Cmd/中键点击卡片）`,
      `Open ${sessionLabel(s)} in a new focused tab (or Cmd/Middle-click card)`,
    );
    if (entry.newTabBtn.title !== newTabTip) {
      entry.newTabBtn.title = newTabTip;
      entry.newTabBtn.setAttribute('aria-label', newTabTip);
    }

    entry.closeBtn.classList.toggle('ws-hidden', !closable);
    if (closable) {
      const closeTip = (!String(s.pane || '').trim() && s.state === 'suspended')
        ? L(`归档已休眠会话 ${sessionLabel(s)}`, `Archive suspended session ${sessionLabel(s)}`)
        : (isSplit
          ? L(`关闭窗格 ${sessionLabel(s)}`, `Close pane ${sessionLabel(s)}`)
          : L(`关闭窗口 ${sessionLabel(s)}`, `Close window ${sessionLabel(s)}`));
      if (entry.closeBtn.title !== closeTip) {
        entry.closeBtn.title = closeTip;
        entry.closeBtn.setAttribute('aria-label', closeTip);
      }
    }
  }

  if (!subs.length) {
    entry.subWrapEl.classList.add('ws-hidden');
    entry.subListEl.classList.add('ws-hidden');
    entry.subSig = '';
    return entry.rootEl;
  }

  entry.subWrapEl.classList.remove('ws-hidden');
  const toggleTxt = L(`↳ ${subs.length} 个子会话 ${subsOpen ? '▾' : '▸'}`, `↳ ${subs.length} subagents ${subsOpen ? '▾' : '▸'}`);
  if (entry.subToggleBtn.textContent !== toggleTxt) entry.subToggleBtn.textContent = toggleTxt;
  entry.subListEl.classList.toggle('ws-hidden', !subsOpen);
  if (!subsOpen) {
    entry.subSig = 'collapsed';
    return entry.rootEl;
  }

  const subSig = `${lang}|${subs.map((c) => `${c.session_id}:${c.state}:${curId === c.session_id ? 1 : 0}:${subagentDisplayName(c)}`).join('|')}`;
  const subNodes = subs.map((c) => reconcileSidebarSubItem(W, c, curId, lang, seenSubIds));
  if (entry.subSig !== subSig) {
    entry.subSig = subSig;
    reconcileKeyed(entry.subListEl, subNodes);
  }
  return entry.rootEl;
}

function parseSidebarWindowOrder(s) {
  const tier = s.state === 'ended' ? 2 : (s.state === 'suspended' ? 1 : 0);
  const tgt = String(s.tmux_target || '');
  const m = tgt.match(/(?:^|:)(\d+)(?:\.(\d+))?$/);
  if (m) {
    return {
      tier,
      hasWin: true,
      win: Number.parseInt(m[1], 10),
      pane: m[2] != null ? Number.parseInt(m[2], 10) : 0,
    };
  }
  return { tier, hasWin: false, win: Number.MAX_SAFE_INTEGER, pane: 0 };
}

function sortSidebarGroupItems(list) {
  if (list.length <= 1) return list;
  return [...list].sort((a, b) => {
    const oa = parseSidebarWindowOrder(a);
    const ob = parseSidebarWindowOrder(b);
    if (oa.tier !== ob.tier) return oa.tier - ob.tier;
    if (oa.hasWin && ob.hasWin) {
      if (oa.win !== ob.win) return oa.win - ob.win;
      if (oa.pane !== ob.pane) return oa.pane - ob.pane;
    } else if (oa.hasWin !== ob.hasWin) {
      return oa.hasWin ? -1 : 1;
    }
    return String(a.session_id || '').localeCompare(String(b.session_id || ''));
  });
}

function reconcileSidebarGroup(W, hbId, g, list, isCollapsed, activeRootId, curId, splitWindowKeys, lang, seenGroupKeys, seenItemIds, seenSubIds) {
  const cKey = hbId === 'local' ? g : `${hbId}:${g}`;
  seenGroupKeys.add(cKey);
  let entry = W.sideGroupMap.get(cKey);
  if (!entry) {
    const caretEl = span('ws-group-caret', '▾');
    const nameEl = h('span', { class: 'ws-group-name trunc' });
    const attnDotEl = h('i', { class: 'dot ws-hidden' });
    const leftEl = h('span', { class: 'row-nowrap', style: 'gap:5px;min-width:0' }, caretEl, nameEl, attnDotEl);
    const cntEl = span('ws-group-cnt tabular', '0');
    const btnEl = h('button', {
      type: 'button',
      class: 'ws-group-btn',
      onclick: () => {
        const willExpand = UI.collapsedGroups.has(entry.cKey);
        if (willExpand) UI.collapsedGroups.delete(entry.cKey);
        else UI.collapsedGroups.add(entry.cKey);
        if (entry.g === NON_TMUX_GROUP) {
          try { localStorage.setItem(NON_TMUX_OPEN_KEY, willExpand ? '1' : '0'); } catch { /* ignore */ }
        }
        saveCollapsedGroups();
        APP.rerender();
      },
    }, leftEl, cntEl);
    const moreBtn = h('button', {
      type: 'button',
      class: 'ws-group-more',
      title: L('整理或清理该分组', 'Organize or clean up this group'),
      'aria-label': L('整理或清理该分组', 'Organize or clean up this group'),
      onclick: (e) => {
        e.stopPropagation();
        APP.openCleanupModal({ hostId: entry.hbId, group: entry.g });
      },
    }, '⋯');
    const headEl = h('div', { class: 'ws-group-head' }, btnEl, moreBtn);
    const bodyEl = h('div', { class: 'ws-group-body' });
    const emptyEl = h('div', { class: 'ws-group-empty' });
    const groupEl = h('div', { class: 'ws-group' }, headEl, bodyEl);
    entry = { groupEl, headEl, btnEl, moreBtn, caretEl, nameEl, attnDotEl, cntEl, bodyEl, emptyEl, cKey, hbId, g, headSig: '' };
    W.sideGroupMap.set(cKey, entry);
  }
  entry.cKey = cKey;
  entry.hbId = hbId;
  entry.g = g;

  const hasSel = list.some((s) => s.session_id === activeRootId);
  const attnSess = g === NON_TMUX_GROUP
    ? null
    : (list.find((s) => ['needs_permission', 'needs_input', 'error'].includes(s.state))
      || list.find((s) => s.state === 'working'));
  const groupUnreadKind = (!attnSess && g !== NON_TMUX_GROUP)
    ? (list.map((s) => (s.state === 'idle' ? sessionUnreadAttentionKind(s.session_id) : '')).find(Boolean) || '')
    : '';
  const activeList = list.filter((s) => s.state !== 'ended');
  const suspCount = activeList.filter((s) => s.state === 'suspended').length;
  const allSuspended = activeList.length > 0 && suspCount === activeList.length;
  const headSig = `${lang}|${isCollapsed ? 1 : 0}|${hasSel ? 1 : 0}|${attnSess?.state || ''}|${groupUnreadKind}|${allSuspended ? 1 : 0}|${suspCount}/${activeList.length}|${list.length}|${groupDisplayName(g)}`;
  if (entry.headSig !== headSig) {
    entry.headSig = headSig;
    const wantGroupCls = `ws-group${isCollapsed ? ' is-collapsed' : ' is-open'}${hasSel ? ' has-sel' : ''}${allSuspended ? ' is-all-suspended' : ''}`;
    if (entry.groupEl.className !== wantGroupCls) entry.groupEl.className = wantGroupCls;
    entry.btnEl.setAttribute('aria-expanded', String(!isCollapsed));
    entry.caretEl.textContent = isCollapsed ? '▸' : '▾';
    const dispName = groupDisplayName(g);
    if (entry.nameEl.textContent !== dispName) entry.nameEl.textContent = dispName;
    if (isCollapsed && attnSess) {
      const wantAttnCls = `dot dot-${attnSess.state}`;
      const wantAttnTip = stateText(attnSess.state);
      if (entry.attnDotEl.className !== wantAttnCls) entry.attnDotEl.className = wantAttnCls;
      if (entry.attnDotEl.title !== wantAttnTip) entry.attnDotEl.title = wantAttnTip;
    } else if (isCollapsed && groupUnreadKind) {
      const wantAttnCls = `dot dot-${groupUnreadKind}`;
      const wantAttnTip = groupUnreadKind === 'feishu_unread'
        ? L('有飞书未读回复', 'Unread Feishu reply')
        : L('有新回复待阅', 'Unread reply');
      if (entry.attnDotEl.className !== wantAttnCls) entry.attnDotEl.className = wantAttnCls;
      if (entry.attnDotEl.title !== wantAttnTip) entry.attnDotEl.title = wantAttnTip;
    } else if (isCollapsed && allSuspended) {
      const wantAttnCls = 'dot dot-suspended';
      const wantAttnTip = L('全部已休眠', 'All suspended');
      if (entry.attnDotEl.className !== wantAttnCls) entry.attnDotEl.className = wantAttnCls;
      if (entry.attnDotEl.title !== wantAttnTip) entry.attnDotEl.title = wantAttnTip;
    } else {
      entry.attnDotEl.classList.add('ws-hidden');
      if (entry.attnDotEl.title) entry.attnDotEl.title = '';
    }
    const wantBtnTip = allSuspended
      ? L('全部已休眠', 'All suspended')
      : (suspCount > 0 && suspCount < activeList.length
        ? L(`${suspCount}/${activeList.length} 已休眠`, `${suspCount}/${activeList.length} suspended`)
        : '');
    if (entry.btnEl.title !== wantBtnTip) entry.btnEl.title = wantBtnTip;
    const cntStr = String(list.length);
    if (entry.cntEl.textContent !== cntStr) entry.cntEl.textContent = cntStr;
    entry.bodyEl.classList.toggle('ws-hidden', isCollapsed);
  }

  if (!isCollapsed) {
    entry.bodyEl.classList.remove('ws-hidden');
    if (list.length) {
      const orderedList = sortSidebarGroupItems(list);
      const itemEls = orderedList.map((s) => reconcileSidebarItem(W, s, g, splitWindowKeys, curId, lang, seenItemIds, seenSubIds));
      reconcileKeyed(entry.bodyEl, itemEls);
    } else {
      const emptyTxt = L('暂无窗口 / 窗格', 'No windows or panes');
      if (entry.emptyEl.textContent !== emptyTxt) entry.emptyEl.textContent = emptyTxt;
      reconcileKeyed(entry.bodyEl, [entry.emptyEl]);
    }
  }
  return entry.groupEl;
}

function reconcileSidebarHost(W, hb, q, activeRootId, curId, splitWindowKeys, lang, seenHostIds, seenGroupKeys, seenItemIds, seenSubIds) {
  seenHostIds.add(hb.id);
  let entry = W.sideHostMap.get(hb.id);
  if (!entry) {
    const caretEl = span('ws-host-caret', '▾');
    const dotEl = h('i', { class: 'dot' });
    const nameEl = h('span', { class: 'ws-host-name' });
    const idEl = span('ws-host-id ws-hidden', hb.id);
    const kindTagEl = span('tag ws-hidden', '');
    const rttEl = span('tag mono rtt-pill ws-hidden', '');
    const toggleBtn = h('button', {
      type: 'button',
      class: 'ws-host-toggle',
      'data-host-toggle': hb.id,
      onclick: () => {
        if (UI.collapsedHosts.has(entry.hid)) UI.collapsedHosts.delete(entry.hid);
        else UI.collapsedHosts.add(entry.hid);
        saveCollapsedHosts();
        APP.rerender();
      },
    }, caretEl, dotEl, nameEl, idEl, kindTagEl, rttEl);
    const backupBtn = h('button', {
      type: 'button',
      class: 'ws-host-backup ws-hidden',
      'data-host-backup': hb.id,
      onclick: () => APP.openBackupModal(entry.hid),
    }, hostBackupIcon());
    const editBtn = h('button', {
      type: 'button',
      class: 'ws-host-edit ws-hidden',
      'data-host-edit': hb.id,
      title: L('配置 / 移除远程机器', 'Configure or remove remote machine'),
      'aria-label': L('配置远程机器', 'Configure remote machine'),
      onclick: () => APP.openEditMachineModal(entry.hid),
    }, '⚙');
    const renameBtn = h('button', {
      type: 'button',
      class: 'ws-host-rename',
      'data-host': hb.id,
      onclick: () => APP.openRenameHostModal(entry.hid),
    }, '✎');
    const totalEl = span('tag tabular', '0');
    const actsEl = h('div', { class: 'row-nowrap ws-host-acts', style: 'gap:4px;flex-shrink:0' }, backupBtn, editBtn, renameBtn, totalEl);
    const headEl = h('div', { class: 'ws-host-head' }, toggleBtn, actsEl);

    const bannerTagEl = span('tag', '');
    const bannerRetryCdEl = span('ws-host-retry-cd tabular ws-hidden', '');
    const bannerPauseBtn = btn(L('停止重试', 'Stop retry'), {
      cls: 'xs ghost ws-host-pause-btn ws-hidden',
      onclick: () => pauseHostRetryApi(entry.hid),
    });
    const bannerProbeBtn = btn(L('重连', 'Retry'), {
      cls: 'xs ws-host-probe-btn',
      onclick: () => probeHostApi(entry.hid),
    });
    const bannerErrEl = h('div', { class: 'ws-host-err ws-hidden' });
    const bannerEl = h('div', { class: 'ws-host-banner ws-hidden' },
      h('div', { class: 'ws-host-banner-top' },
        bannerTagEl,
        bannerRetryCdEl,
        h('div', { class: 'ws-host-banner-acts' }, bannerPauseBtn, bannerProbeBtn)),
      bannerErrEl);

    const rebootTitleEl = span('ws-host-reboot-title', '');
    const rebootMetaEl = span('ws-host-reboot-meta tabular', '');
    const rebootRestoreBtn = btn(L('一键恢复', 'Restore'), {
      cls: 'xs primary ws-host-reboot-btn',
      onclick: () => APP.openBackupModal(entry.hid),
    });
    const rebootBannerEl = h('div', { class: 'ws-host-reboot-banner' },
      h('div', { class: 'ws-host-reboot-info' }, rebootTitleEl, rebootMetaEl),
      rebootRestoreBtn);

    const emptyHostEl = h('div', { class: 'dim ws-empty-host', style: 'font-size:12px;padding:2px 8px' }, L('暂无活跃会话', 'No active sessions'));
    const suspGroupsBtn = h('button', {
      type: 'button',
      class: 'ws-sub-toggle ws-host-susp-toggle',
      onclick: (e) => {
        e.stopPropagation();
        const key = `host-susp:${entry.hid}`;
        if (UI.open.has(key)) UI.open.delete(key);
        else UI.open.add(key);
        APP.rerender();
      },
    });
    const hostEl = h('div', { class: 'ws-host-block', 'data-host-id': hb.id });
    entry = {
      hostEl,
      headEl,
      caretEl,
      dotEl,
      nameEl,
      idEl,
      kindTagEl,
      rttEl,
      toggleBtn,
      backupBtn,
      editBtn,
      renameBtn,
      totalEl,
      bannerEl,
      bannerTagEl,
      bannerRetryCdEl,
      bannerPauseBtn,
      bannerProbeBtn,
      bannerErrEl,
      rebootBannerEl,
      rebootTitleEl,
      rebootMetaEl,
      rebootRestoreBtn,
      suspGroupsBtn,
      emptyHostEl,
      hid: hb.id,
      headSig: '',
      bannerSig: '',
      rebootBannerSig: '',
    };
    W.sideHostMap.set(hb.id, entry);
  }
  entry.hid = hb.id;

  const hRec = S.hosts.get(hb.id);
  const hStatus = hRec?.status || 'online';
  const hKind = hRec?.kind || (hb.id === 'local' ? 'local' : 'peer');
  const hName = hostDisplayName(hb.id, [...hb.groups.values()][0]?.[0]);
  const isRemote = hb.id !== 'local';
  const lat = hostLatencyInfo(hb.id, hRec);
  const hostCollapsed = !q && UI.collapsedHosts.has(hb.id);
  const bkRec = S.hostBackups.get(hb.id);
  const supportsBackup = hKind === 'local' || hKind === 'ssh';
  const bkHeadSig = bkRec
    ? `${bkRec.has_snapshot ? 1 : 0}:${bkRec.reboot_restore_recommended ? 1 : 0}:${bkRec.session_count || 0}:${bkRec.pane_count || 0}:${bkRec.zellij_session_count || 0}:${bkRec.resumable_agent_count || 0}:${bkRec.working_count || 0}:${bkRec.latest_created_ms || 0}`
    : '';
  const headSig = `${lang}|${hostCollapsed ? 1 : 0}|${hStatus}|${hKind}|${hName}|${S.conn}|${S.hubRttMs ?? ''}|${lat.rttMs ?? ''}|${hRec?.rtt_ms ?? ''}|${hRec?.sync_ms ?? ''}|${hRec?.active_endpoint || ''}|${hb.total}|${supportsBackup ? 1 : 0}|${bkHeadSig}`;

  if (entry.headSig !== headSig) {
    entry.headSig = headSig;
    const wantBlockCls = `ws-host-block${hostCollapsed ? ' is-collapsed' : ''}`;
    if (entry.hostEl.className !== wantBlockCls) entry.hostEl.className = wantBlockCls;
    const hasSync = isRemote && hStatus !== 'offline' && typeof hRec?.sync_ms === 'number' && Number.isFinite(hRec.sync_ms) && hRec.sync_ms >= 0;
    const hostDotTip = [
      hName,
      hostStatusLabel(hStatus),
      lat.show ? fmtRtt(lat.rttMs) : '',
      hasSync ? L(`同步 ${fmtRtt(hRec.sync_ms)}`, `Sync ${fmtRtt(hRec.sync_ms)}`) : '',
      hRec?.active_endpoint ? `(${hRec.active_endpoint})` : '',
    ].filter(Boolean).join(' · ');
    const toggleHostTip = hostCollapsed
      ? L(`展开主机 ${hName}`, `Expand host ${hName}`)
      : L(`收起主机 ${hName}`, `Collapse host ${hName}`);

    entry.caretEl.textContent = hostCollapsed ? '▸' : '▾';
    entry.toggleBtn.setAttribute('aria-expanded', String(!hostCollapsed));
    entry.toggleBtn.setAttribute('aria-label', toggleHostTip);
    if (entry.toggleBtn.title !== toggleHostTip) entry.toggleBtn.title = toggleHostTip;

    const wantDotCls = `dot dot-${hStatus}`;
    if (entry.dotEl.className !== wantDotCls) entry.dotEl.className = wantDotCls;
    if (entry.dotEl.title !== hostDotTip) entry.dotEl.title = hostDotTip;

    const wantNameTip = isRemote && hb.id !== hName ? `${hName} (${hb.id})` : hName;
    if (entry.nameEl.title !== wantNameTip) entry.nameEl.title = wantNameTip;
    if (entry.nameEl.textContent !== hName) entry.nameEl.textContent = hName;

    entry.idEl.classList.toggle('ws-hidden', !(isRemote && hb.id !== hName));
    if (isRemote && hb.id !== hName && entry.idEl.textContent !== hb.id) entry.idEl.textContent = hb.id;

    entry.editBtn.classList.toggle('ws-hidden', !isRemote);
    if (isRemote) {
      const editTip = L(`配置远程机器 ${hName} (${hb.id})`, `Configure remote machine ${hName} (${hb.id})`);
      if (entry.editBtn.title !== editTip) entry.editBtn.title = editTip;
    }

    if (hKind !== 'local') {
      entry.kindTagEl.classList.remove('ws-hidden');
      const kTxt = hKind === 'ssh' ? 'SSH' : 'Peer';
      if (entry.kindTagEl.textContent !== kTxt) entry.kindTagEl.textContent = kTxt;
    } else {
      entry.kindTagEl.classList.add('ws-hidden');
    }

    patchRttBadgeEl(entry.rttEl, lat);

    entry.backupBtn.classList.toggle('ws-hidden', !supportsBackup);
    if (supportsBackup) {
      const wantBackupCls = `ws-host-backup${bkRec?.reboot_restore_recommended ? ' has-reboot-rec' : ''}`;
      if (entry.backupBtn.className !== wantBackupCls) entry.backupBtn.className = wantBackupCls;
      const backupTip = L('备份快照与重启恢复', 'Backup & Reboot Restore');
      if (entry.backupBtn.title !== backupTip) {
        entry.backupBtn.title = backupTip;
        entry.backupBtn.setAttribute('aria-label', backupTip);
      }
    }

    const renameTip = L(`重命名主机 ${hName}`, `Rename host ${hName}`);
    if (entry.renameBtn.title !== renameTip) {
      entry.renameBtn.title = renameTip;
      entry.renameBtn.setAttribute('aria-label', renameTip);
    }
    const totStr = String(hb.total);
    if (entry.totalEl.textContent !== totStr) entry.totalEl.textContent = totStr;
  }

  const showBanner = isRemote && (hStatus === 'degraded' || hStatus === 'offline');
  const retryPaused = Boolean(hRec?.retry_paused);
  const retryCd = showBanner && !retryPaused ? formatRetryCountdown(hRec?.next_retry_ms) : '';
  const pauseBusy = UI.busy.has(`pause-host:${hb.id}`);
  const probeBusy = UI.busy.has(`probe-host:${hb.id}`);
  if (showBanner) {
    const bSig = `${lang}|${hStatus}|${retryPaused ? 1 : 0}|${retryCd}|${pauseBusy ? 1 : 0}|${probeBusy ? 1 : 0}|${hRec?.error || ''}|${hName}`;
    if (entry.bannerSig !== bSig) {
      entry.bannerSig = bSig;
      const wantBannerCls = `ws-host-banner is-${hStatus}${retryPaused ? ' is-paused' : ''}`;
      if (entry.bannerEl.className !== wantBannerCls) entry.bannerEl.className = wantBannerCls;
      const wantTagCls = `tag ${hStatus === 'offline' ? 'soft-red' : 'soft-amber'}`;
      if (entry.bannerTagEl.className !== wantTagCls) entry.bannerTagEl.className = wantTagCls;
      const stLbl = hostStatusLabel(hStatus);
      if (entry.bannerTagEl.textContent !== stLbl) entry.bannerTagEl.textContent = stLbl;

      if (retryPaused) {
        entry.bannerRetryCdEl.className = 'ws-host-retry-cd ws-host-paused-txt';
        const pausedTxt = L('已停止重试', 'Auto-retry paused');
        if (entry.bannerRetryCdEl.textContent !== pausedTxt) entry.bannerRetryCdEl.textContent = pausedTxt;
      } else if (retryCd) {
        entry.bannerRetryCdEl.className = 'ws-host-retry-cd tabular';
        if (entry.bannerRetryCdEl.textContent !== retryCd) entry.bannerRetryCdEl.textContent = retryCd;
      } else {
        entry.bannerRetryCdEl.className = 'ws-host-retry-cd tabular ws-hidden';
      }

      entry.bannerPauseBtn.classList.toggle('ws-hidden', retryPaused);
      if (!retryPaused) {
        const wantPauseCls = `btn xs ghost ws-host-pause-btn${pauseBusy ? ' is-busy' : ''}`;
        if (entry.bannerPauseBtn.className !== wantPauseCls) entry.bannerPauseBtn.className = wantPauseCls;
        entry.bannerPauseBtn.disabled = pauseBusy;
        entry.bannerPauseBtn.textContent = L('停止重试', 'Stop retry');
        entry.bannerPauseBtn.title = L(`停止自动重试主机 ${hName}`, `Pause automatic retries for host ${hName}`);
      }
      const wantProbeCls = `btn xs ws-host-probe-btn${probeBusy ? ' is-busy' : ''}`;
      if (entry.bannerProbeBtn.className !== wantProbeCls) entry.bannerProbeBtn.className = wantProbeCls;
      entry.bannerProbeBtn.disabled = probeBusy;
      entry.bannerProbeBtn.textContent = L('重连', 'Retry');
      entry.bannerProbeBtn.title = retryPaused
        ? L(`恢复并重新连接主机 ${hName}`, `Resume and reconnect host ${hName}`)
        : L(`立即重新探测主机 ${hName}`, `Probe and reconnect host ${hName} now`);

      if (hRec?.error) {
        entry.bannerErrEl.className = 'ws-host-err';
        if (entry.bannerErrEl.title !== hRec.error) entry.bannerErrEl.title = hRec.error;
        if (entry.bannerErrEl.textContent !== hRec.error) entry.bannerErrEl.textContent = hRec.error;
      } else {
        entry.bannerErrEl.className = 'ws-host-err ws-hidden';
      }
    }
  } else {
    entry.bannerSig = '';
  }

  const showRebootBanner = Boolean(supportsBackup && bkRec?.reboot_restore_recommended);
  if (showRebootBanner) {
    const sc = bkRec?.session_count || 0;
    const pc = bkRec?.pane_count || 0;
    const zc = bkRec?.zellij_session_count || 0;
    const rc = bkRec?.resumable_agent_count || 0;
    const rbSig = `${lang}|${sc}|${pc}|${zc}|${rc}|${bkRec?.latest_created_ms || 0}|${hName}`;
    if (entry.rebootBannerSig !== rbSig) {
      entry.rebootBannerSig = rbSig;
      const titleTxt = L('检测到重启后会话未恢复', 'Pre-reboot snapshot ready');
      if (entry.rebootTitleEl.textContent !== titleTxt) entry.rebootTitleEl.textContent = titleTxt;
      const countsParts = [];
      if (sc > 0 || pc > 0 || zc === 0) {
        countsParts.push(L(`${sc} 会话 / ${pc} 窗格`, `${sc} sessions / ${pc} panes`));
      }
      if (zc > 0) {
        countsParts.push(L(`${zc} Zellij`, `${zc} Zellij`));
      }
      if (rc > 0) {
        countsParts.push(L(`可续聊 ${rc}`, `${rc} resumable`));
      }
      const metaTxt = countsParts.join(' · ');
      if (entry.rebootMetaEl.textContent !== metaTxt) entry.rebootMetaEl.textContent = metaTxt;
      const btnTxt = L('一键恢复', 'Restore');
      if (entry.rebootRestoreBtn.textContent !== btnTxt) entry.rebootRestoreBtn.textContent = btnTxt;
      const btnTip = L(`打开主机 ${hName} 的一键恢复控制台`, `Open backup & restore modal for ${hName}`);
      if (entry.rebootRestoreBtn.title !== btnTip) {
        entry.rebootRestoreBtn.title = btnTip;
        entry.rebootRestoreBtn.setAttribute('aria-label', btnTip);
      }
    }
  } else {
    entry.rebootBannerSig = '';
  }

  let bodyNodes = [];
  if (!hostCollapsed) {
    const isBottomAgentGroup = (g) => g === AGENT_AUTO_TMUX_SESSION || g === 'starfane-session';
    const sortedGroups = [...hb.groups.entries()].sort((a, b) => {
      if (a[0] === NON_TMUX_GROUP) return 1;
      if (b[0] === NON_TMUX_GROUP) return -1;
      if (isBottomAgentGroup(a[0]) && !isBottomAgentGroup(b[0])) return 1;
      if (isBottomAgentGroup(b[0]) && !isBottomAgentGroup(a[0])) return -1;
      const emptyA = a[1].length === 0 ? 1 : 0;
      const emptyB = b[1].length === 0 ? 1 : 0;
      return emptyA - emptyB || a[0].localeCompare(b[0]);
    });
    if (sortedGroups.length) {
      const canFoldSuspGroups = !q && !UI.showAllSuspended;
      const primaryGroups = [];
      const foldedSuspGroups = [];
      let foldedSuspSessions = 0;
      for (const [g, list] of sortedGroups) {
        const hasSel = list.some((s) => s.session_id === activeRootId);
        const allSusp = list.length > 0 && list.every((s) => s.state === 'suspended');
        if (canFoldSuspGroups && allSusp && !hasSel) {
          foldedSuspGroups.push([g, list]);
          foldedSuspSessions += list.length;
        } else {
          primaryGroups.push([g, list]);
        }
      }
      const renderGroup = ([g, list]) => {
        const cKey = hb.id === 'local' ? g : `${hb.id}:${g}`;
        const isCollapsed = !q && UI.collapsedGroups.has(cKey);
        return reconcileSidebarGroup(W, hb.id, g, list, isCollapsed, activeRootId, curId, splitWindowKeys, lang, seenGroupKeys, seenItemIds, seenSubIds);
      };
      bodyNodes = primaryGroups.map(renderGroup);
      if (foldedSuspGroups.length) {
        const hostSuspKey = `host-susp:${hb.id}`;
        const hostSuspOpen = UI.open.has(hostSuspKey);
        const toggleTxt = L(
          `↳ 已休眠分组 (${foldedSuspGroups.length} 组 · ${foldedSuspSessions} 会话) ${hostSuspOpen ? '▾' : '▸'}`,
          `↳ Suspended groups (${foldedSuspGroups.length} · ${foldedSuspSessions}) ${hostSuspOpen ? '▾' : '▸'}`,
        );
        if (entry.suspGroupsBtn.textContent !== toggleTxt) entry.suspGroupsBtn.textContent = toggleTxt;
        entry.suspGroupsBtn.setAttribute('aria-expanded', String(hostSuspOpen));
        bodyNodes.push(entry.suspGroupsBtn);
        if (hostSuspOpen) {
          bodyNodes.push(...foldedSuspGroups.map(renderGroup));
        }
      }
    } else {
      const empTxt = L('暂无活跃会话', 'No active sessions');
      if (entry.emptyHostEl.textContent !== empTxt) entry.emptyHostEl.textContent = empTxt;
      bodyNodes = [entry.emptyHostEl];
    }
  }

  reconcileKeyed(entry.hostEl, [
    entry.headEl,
    ...(showBanner ? [entry.bannerEl] : []),
    ...(showRebootBanner ? [entry.rebootBannerEl] : []),
    ...bodyNodes,
  ]);
  return entry.hostEl;
}

export function createWorkspaceShell() {
  initSessionSearchShortcuts();
  const sideCount = span('tag tabular', '0');
  const sideSearch = h('input', {
    class: 'inp sm',
    type: 'search',
    placeholder: L('搜索会话 / 目录… (⌘K)', 'Search sessions… (⌘K)'),
    title: L('搜索主机、会话、窗口或工作目录（⌘K 切换全文搜索）', 'Search host, session, window, or directory (⌘K full-text)'),
    autocomplete: 'off',
    'data-draft': 'ws:filter',
    value: draft('ws:filter'),
    oninput: (e) => { UI.drafts.set('ws:filter', e.target.value); onSidebarSearchInput(); },
    onkeydown: (e) => onSidebarSearchKeydown(e, UI.wsShell),
  });
  const searchModeToggle = createSearchModeToggle();
  const sideToggleSlot = h('span');
  const sideFtCtaSlot = h('div', { class: 'ws-ft-cta-slot ws-hidden' });
  const sideChips = h('div', { class: 'chips' });
  const sideShowEnded = h('input', {
    type: 'checkbox',
    checked: UI.showEnded,
    onchange: async (e) => {
      UI.showEnded = e.target.checked;
      if (UI.showEnded) {
        try {
          const list = await api('GET', `/api/sessions${qs({ subagents: 1, ended: 1 })}`);
          (list || []).forEach(upsertSession);
        } catch { /* fallback */ }
      } else {
        for (const [id, s] of S.sessions.entries()) if (s.state === 'ended') S.sessions.delete(id);
        bumpSessionsRev();
        pickDefaultSession();
      }
      APP.schedule();
    },
  });
  const sideSuspBtn = h('button', {
    type: 'button',
    class: 'chip ws-susp-mode-btn ws-hidden',
    onclick: () => {
      setShowAllSuspended(!UI.showAllSuspended);
      APP.rerender();
    },
  });
  const sideList = h('div', { class: 'ws-side-list' });
  sideList.addEventListener('pointerleave', () => cancelHoverPrefetch());
  const sideCloseBtn = h('button', {
    type: 'button',
    class: 'ws-side-close',
    'aria-label': L('关闭会话列表', 'Close sessions list'),
    title: L('关闭', 'Close'),
    onclick: () => { UI.mobileSessionsOpen = false; APP.rerender(); },
  }, '×');
  const sideBackdrop = h('div', {
    class: 'ws-side-backdrop',
    'aria-hidden': 'true',
    onclick: () => { UI.mobileSessionsOpen = false; APP.rerender(); },
  });
  const sideAddMachineBtn = h('button', {
    type: 'button',
    class: 'ws-add-machine-btn',
    'data-testid': 'add-machine-btn',
    title: L('添加 SSH / Peer / Bridge 远程机器，支持从 ~/.ssh/config 选择导入', 'Add an SSH, Peer, or Bridge remote machine (with selectable ~/.ssh/config import)'),
    onclick: () => APP.openAddMachineModal(),
  }, h('span', { class: 'ws-add-machine-plus', 'aria-hidden': 'true' }, '+'), h('span', null, L('添加机器', 'Add Machine')));
  const sideUpgradeAgentsBtn = h('button', {
    type: 'button',
    class: 'ws-add-machine-btn ws-upgrade-agents-btn',
    'data-testid': 'agent-upgrade-btn',
    title: L('查看全节点 claude / codex / agy / dsh 版本并一键安全升级', 'Inspect claude / codex / agy / dsh versions across all hosts and upgrade safely'),
    onclick: () => APP.openAgentUpgradeModal?.(),
  }, h('span', { class: 'ws-add-machine-plus', 'aria-hidden': 'true' }, '↑'), h('span', null, L('Agent 升级', 'Upgrades')));
  const sideFoot = h('div', { class: 'ws-side-foot' }, sideAddMachineBtn, sideUpgradeAgentsBtn);
  const sidebar = h('aside', { class: 'ws-sidebar', 'aria-label': L('会话列表', 'Sessions') },
    h('div', { class: 'ws-side-head' },
      h('div', { class: 'ws-side-top' },
        h('div', { class: 'ws-side-title' }, L('会话列表', 'Sessions'), sideCount),
        h('div', { class: 'row-nowrap ws-side-top-acts', style: 'gap:6px' },
          btn(L('整理', 'Clean'), { cls: 'sm ghost ws-clean-btn', title: L('批量休眠空闲会话、清理已休眠占位与配置防爆策略', 'Batch suspend idle sessions, clean up suspended windows, and configure safeguards'), onclick: () => APP.openCleanupModal() }),
          btn([span('ws-new-desk', L('+ 新建交互会话', '+ New Session')), span('ws-new-mob', L('+ 新建', '+ New'))], { cls: 'sm', title: L('在 tmux 中新开 claude / codex / agy / dsh 交互会话（快捷键 n）', 'Spawn interactive claude / codex / agy / dsh session in tmux (shortcut n)'), onclick: () => APP.openSpawnModal() }),
          sideCloseBtn)),
      h('div', { class: 'ws-search-row' }, sideSearch, searchModeToggle),
      sideFtCtaSlot,
      h('div', { class: 'row ws-side-filter-row' }, sideChips),
      h('div', { class: 'ws-side-opts-row' },
        h('div', { class: 'ws-side-opts-l' },
          sideSuspBtn,
          h('label', { class: 'ws-side-ended-lbl' }, sideShowEnded, L('含已结束', 'Show ended'))),
        sideToggleSlot)),
    sideList,
    sideFoot);

  const headEl = h('header', { class: 'ws-chat-head' });
  const crumbEl = h('div', { class: 'sub-crumb ws-hidden' });
  const reopenBtn = h('button', {
    type: 'button',
    class: 'outline-reopen-btn ws-hidden',
    title: L('展开提问目录', 'Open prompt outline'),
    onclick: () => setOutlineCollapsed(false),
  });
  const docsFloatSlot = h('div', { class: 'docs-float-wrap ws-hidden' });
  const cornerDock = h('div', { class: 'ws-corner-dock ws-hidden' }, reopenBtn, docsFloatSlot);
  const vp = h('div', { class: 'term-viewport' });
  let scrollRaf = 0;
  vp.addEventListener('scroll', () => {
    if (scrollRaf) return;
    scrollRaf = requestAnimationFrame(() => {
      scrollRaf = 0;
      syncScrollLatestBtn(vp);
    });
  }, { passive: true });
  const latestBtn = h('button', {
    type: 'button',
    class: 'scroll-latest-btn',
    onclick: () => {
      cancelActiveJump({ clearLock: true });
      const s = currentSession();
      const isRaw = !s || s.agent === 'shell' || UI.outputMode === 'raw';
      const tr = s && !isRaw ? S.transcripts.get(s.session_id) : null;
      const pv = s && isRaw && s.pane ? S.previews.get(pvKeyOf(s.pane)) : null;
      const needsRefresh = Boolean(s && s.state !== 'ended' && (
        isRaw
          ? (!pv || !pv.updatedMs || (Date.now() - pv.updatedMs) > 3000)
          : (!tr || !tr.updatedMs || (Date.now() - tr.updatedMs) > 3000 || tr.autoPollPaused)
      ));
      if (needsRefresh) {
        vp.scrollTop = vp.scrollHeight;
        syncScrollLatestBtn(vp);
        loadSessionOutput(s, { silent: !tr?.autoPollPaused });
      } else {
        vp.scrollTo({ top: vp.scrollHeight, behavior: 'smooth' });
      }
    },
  }, L('↓ 回到最新', '↓ Latest'));
  const chatStage = h('div', { class: 'chat-stage' }, vp, latestBtn);
  const slashEl = h('div', { class: 'slash-menu ws-hidden' });
  const fileSuggestEl = h('div', { class: 'file-suggest-menu ws-hidden' });
  const modeBtns = [['direct', L('直接发送', 'Direct')], ['feature', L('新功能协作', 'Feature Pipeline')], ['debug', L('两速查错', 'Two-Speed Debug')]].map(([k, l]) => h('button', {
    type: 'button',
    role: 'tab',
    class: 'mode-btn',
    'data-mode': k,
    onclick: () => {
      UI.composerMode = k;
      if (k !== 'direct') UI.composerExpanded = false;
      closeSlashMenu();
      closeFileSuggestMenu();
      APP.rerender();
    },
  }, l));
  const modeHint = h('span', { class: 'dim mode-hint', style: 'font-size:12px' });
  const modeBar = h('div', { class: 'mode-bar' },
    h('div', { class: 'mode-seg', role: 'tablist', 'aria-label': L('输入模式', 'Composer mode') }, modeBtns),
    modeHint);
  const attachBar = h('div', { class: 'attach-bar ws-hidden' });
  const deliveryAlertEl = h('div', { class: 'ws-hidden' });
  const ta = h('textarea', {
    id: 'composer-input',
    rows: '2',
    class: 'composer-ta',
    placeholder: L('发消息给当前会话…（输入 / 唤出命令，Cmd+Enter 发送）', 'Message this session… (/ for commands, Cmd+Enter to send)'),
  });
  const renderDeliveryAlert = (sess) => {
    const sid = sess?.session_id || comp.sid;
    const s = sess || (sid ? S.sessions.get(sid) : null);
    let issue = sid ? composerDeliveryIssues.get(sid) : null;
    if (issue && issue.status === 'unconfirmed' && issue.sentNorm && sid) {
      const tr = S.transcripts.get(sid);
      if (tr?.state === 'ok' && Array.isArray(tr.messages) && tr.messages.length) {
        const startSeq = Number.isFinite(tr.startSeq) ? tr.startSeq : 0;
        const floor = Number.isFinite(issue.anchorTotal) ? issue.anchorTotal : 0;
        let landed = false;
        for (let i = tr.messages.length - 1; i >= 0; i--) {
          if (startSeq + i < floor) break;
          const m = tr.messages[i];
          if (m?.role === 'user' && normalizeTurnText(m.text || '') === issue.sentNorm) {
            landed = true;
            break;
          }
        }
        if (landed) {
          const prevRaw = issue.rawBefore;
          composerDeliveryIssues.delete(sid);
          issue = null;
          const dk = `ws:msg:${sid}`;
          if (typeof prevRaw === 'string' && prevRaw) {
            if (comp.sid === sid && ta.value === prevRaw) {
              UI.drafts.delete(dk);
              UI.composerExpanded = false;
              ta.value = '';
              ta.style.height = 'auto';
              autoGrow(ta);
              syncTaMetrics();
              comp.lastSel = { sid, start: 0, end: 0 };
            } else if (UI.drafts.get(dk) === prevRaw) {
              UI.drafts.delete(dk);
            }
          }
        }
      }
    }
    const lang = getLang();
    const busy = sid ? UI.busy.has(`send:${sid}`) : false;
    const visible = Boolean(issue && UI.composerMode === 'direct' && s && !s.is_subagent && s.state !== 'ended');
    const sig = visible
      ? `${sid}|${issue.status}|${issue.ts}|${issue.reason}|${s.pane || ''}|${busy ? 1 : 0}|${lang}`
      : '';
    if (deliveryAlertEl.dataset.sig === sig && deliveryAlertEl.classList.contains('ws-hidden') === !visible) return;
    deliveryAlertEl.dataset.sig = sig;
    if (!visible) {
      deliveryAlertEl.classList.add('ws-hidden');
      deliveryAlertEl.replaceChildren();
      return;
    }
    const isErr = issue.status === 'failed' || issue.status === 'error';
    const title = issue.status === 'unconfirmed'
      ? L('投递未确认 · 草稿已保留', 'Delivery unconfirmed · Draft preserved')
      : (issue.status === 'queued'
        ? L('未能直接注入终端 · 草稿已保留', 'Not injected into terminal · Draft preserved')
        : L('消息未送达 · 草稿已保留', 'Message not delivered · Draft preserved'));
    deliveryAlertEl.classList.remove('ws-hidden');
    deliveryAlertEl.replaceChildren(
      h('div', {
        class: `callout ${isErr ? 'err' : 'warn'}`,
        'data-delivery-issue': issue.status,
        style: 'display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;padding:8px 12px;margin:0',
      },
      h('div', { class: 'stack-xs grow', style: 'min-width:0' },
        h('strong', { style: 'font-size:12.5px' }, title),
        h('span', { style: 'font-size:12px;word-break:break-word' }, issue.reason)),
      h('div', { class: 'row-nowrap', style: 'gap:6px;flex-shrink:0' },
        btn(L('重试发送', 'Retry'), { cls: 'sm', busyKey: `send:${sid}`, onclick: () => sendDirect() }),
        s.pane ? btn(L('查看终端', 'Inspect terminal'), {
          cls: 'ghost xs',
          onclick: () => {
            UI.outputMode = 'raw';
            loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: false });
            APP.rerender();
          },
        }) : null,
        btn(L('关闭', 'Dismiss'), {
          cls: 'ghost xs',
          onclick: () => {
            composerDeliveryIssues.delete(sid);
            renderDeliveryAlert(s);
          },
        }))),
    );
  };
  const sendDirect = () => {
    const sid = comp.sid;
    const s = sid ? S.sessions.get(sid) : null;
    if (!s) return;
    if (UI.busy.has(`send:${sid}`)) return;
    const dk = `ws:msg:${sid}`;
    const rawBefore = ta.value || '';
    const text = rawBefore.trim();
    const attsSnapshot = [...(UI.attachments.get(sid) || [])];
    const sentAttIds = new Set(attsSnapshot.map((a) => a.id));
    if (attsSnapshot.some((a) => a.status === 'uploading')) { toast(L('图片仍在上传中，请稍候再发送', 'Image still uploading, please wait'), 'warn'); return; }
    if (!text && !attsSnapshot.length) { toast(L('请输入要发送的内容、图片或粘贴片段', 'Enter a message, image, or pasted snippet'), 'warn'); return; }
    closeSlashMenu();
    closeFileSuggestMenu();
    UI.mobileComposerToolsOpen = false;

    const curTr = S.transcripts.get(sid);
    const useOptimistic = s.agent !== 'shell' && !curTr?.unsupported && UI.outputMode === 'reading' && UI.composerMode === 'direct';
    let optNonce = null;
    if (useOptimistic) {
      let anchorPvHash = '';
      let anchorTermTotal = 0;
      let anchorTermTrailingUser = '';
      if ((!curTr || curTr.source !== 'transcript') && s.pane) {
        const pv = S.previews.get(pvKeyOf(s.pane, pvModeOf(s.pane)));
        if (pv?.text?.trim()) {
          anchorPvHash = pv.hash || '';
          const termTurns = parseTerminalTurnsCached(pv.text, pv.hash, s.agent);
          anchorTermTotal = termTurns.length;
          const lastTerm = termTurns[termTurns.length - 1];
          if (lastTerm?.role === 'user') anchorTermTrailingUser = normalizeTurnText(lastTerm.text);
        }
      }
      const optEntry = addOptimisticTurn(sid, {
        text,
        rawBefore,
        attachments: attsSnapshot,
        anchor_pv_hash: anchorPvHash,
        anchor_term_total: anchorTermTotal,
        anchor_term_trailing_user: anchorTermTrailingUser,
      });
      optNonce = optEntry?.nonce || null;
      composerDeliveryIssues.delete(sid);
      renderDeliveryAlert(s);
      // Clear composer & sent attachments immediately in the same frame; rawBefore + attsSnapshot stay safe in memory.
      UI.drafts.delete(dk);
      UI.composerExpanded = false;
      ta.value = '';
      ta.style.height = 'auto';
      autoGrow(ta);
      syncTaMetrics();
      comp.lastSel = { sid, start: 0, end: 0 };
      const curAtts = UI.attachments.get(sid) || [];
      const keptAtts = curAtts.filter((a) => !sentAttIds.has(a.id));
      if (keptAtts.length) UI.attachments.set(sid, keptAtts);
      else UI.attachments.delete(sid);
      renderAttachBar(sid);
      UI.forceScrollBottomSid = sid;
      notifyOutputUpdated(sid);
      if (typeof window !== 'undefined' && window.innerWidth > 768) {
        ta.focus({ preventScroll: true });
      }
    } else {
      UI.drafts.set(dk, rawBefore);
    }

    const rollbackOptimistic = () => {
      if (!useOptimistic || !optNonce) return;
      removeOptimisticTurn(sid, optNonce);
      if (rawBefore) {
        if (comp.sid === sid) {
          if (!ta.value.trim()) {
            UI.drafts.set(dk, rawBefore);
            ta.value = rawBefore;
            ta.style.height = 'auto';
            autoGrow(ta);
            syncTaMetrics();
            comp.lastSel = { sid, start: rawBefore.length, end: rawBefore.length };
          }
        } else if (!draft(dk).trim()) {
          UI.drafts.set(dk, rawBefore);
        }
      }
      if (attsSnapshot.length) {
        const curAtts = UI.attachments.get(sid) || [];
        const existingIds = new Set(curAtts.map((a) => a.id));
        const restored = [...attsSnapshot.filter((a) => !existingIds.has(a.id)), ...curAtts];
        UI.attachments.set(sid, restored);
        if (comp.sid === sid) renderAttachBar(sid);
      }
      notifyOutputUpdated(sid);
    };

    act(`send:${sid}`, async () => {
      const payload = { target: { type: 'session', id: sid }, text, interactive: true };
      if (attsSnapshot.length) {
        payload.attachments = attsSnapshot.map((a) => (a.kind === 'image'
          ? { kind: 'image', title: a.title, path: a.path, ...(a.token ? { token: a.token } : {}) }
          : { kind: 'text', title: a.title, content: a.content, ...(a.token ? { token: a.token } : {}) }));
      }
      let r;
      try {
        r = await api('POST', '/api/dispatch', payload);
      } catch (e) {
        // Preserve draft and attachments on network/HTTP error and surface 1-click Retry.
        rollbackOptimistic();
        if (!useOptimistic && !UI.drafts.has(dk) && rawBefore) UI.drafts.set(dk, rawBefore);
        composerDeliveryIssues.set(sid, {
          status: 'error',
          reason: errText(e),
          report: null,
          ts: Date.now(),
        });
        renderDeliveryAlert(S.sessions.get(sid) || s);
        if (comp.sid === sid) {
          ta.focus({ preventScroll: true });
          return { __inlineHandled: true };
        }
        throw e;
      }

      const delivered = Boolean(r && (r.status === 'delivered' || r.status === 'sent'));
      if (!delivered) {
        // NEVER silently wipe composer draft or attachments when delivery failed, queued, or unconfirmed.
        rollbackOptimistic();
        if (!useOptimistic && !UI.drafts.has(dk) && rawBefore) UI.drafts.set(dk, rawBefore);
        const anchorTr = S.transcripts.get(sid);
        const anchorTotal = Number.isFinite(anchorTr?.totalMessages)
          ? Math.max(0, anchorTr.totalMessages - 1)
          : 0;
        composerDeliveryIssues.set(sid, {
          status: r?.status || 'failed',
          reason: describeDeliveryIssue(r),
          report: r,
          ts: Date.now(),
          sentNorm: text ? normalizeTurnText(text) : '',
          rawBefore,
          anchorTotal,
        });
        renderDeliveryAlert(S.sessions.get(sid) || s);
        if (comp.sid === sid) {
          ta.focus({ preventScroll: true });
          return { ...r, __inlineHandled: true };
        }
        return r;
      }

      composerDeliveryIssues.delete(sid);
      if (useOptimistic && optNonce) {
        updateOptimisticTurnStatus(sid, optNonce, 'sent');
        reconcileOptimisticTurns(sid, S.transcripts.get(sid));
        notifyOutputUpdated(sid);
      } else {
        const curAtts = UI.attachments.get(sid) || [];
        const keptAtts = curAtts.filter((a) => !sentAttIds.has(a.id));
        if (keptAtts.length) UI.attachments.set(sid, keptAtts);
        else UI.attachments.delete(sid);

        if (comp.sid === sid) {
          // Only clear the textarea if the user has not already started typing a new message in-flight.
          if (ta.value === rawBefore) {
            UI.drafts.delete(dk);
            UI.composerExpanded = false;
            ta.value = '';
            ta.style.height = 'auto';
            autoGrow(ta);
            syncTaMetrics();
            comp.lastSel = { sid, start: 0, end: 0 };
          } else {
            UI.drafts.set(dk, ta.value);
          }
          renderAttachBar(sid);
        } else if (draft(dk) === rawBefore) {
          UI.drafts.delete(dk);
        }
      }
      renderDeliveryAlert(S.sessions.get(sid) || s);
      if (s.pane) {
        const hid = hostOf(s);
        const hRec = isRemoteHost(hid) ? S.hosts.get(hid) : null;
        const rttShift = isRemoteHost(hid) && typeof hRec?.rtt_ms === 'number' && Number.isFinite(hRec.rtt_ms)
          ? Math.max(0, Math.min(300, Math.round(hRec.rtt_ms)))
          : 0;
        if (useOptimistic && optNonce && S.conn === 'live') {
          if (s.agent === 'dsh') {
            setTimeout(() => {
              const cur = S.sessions.get(sid) || s;
              if (cur?.pane) loadPreview(cur.pane, { mode: pvModeOf(cur.pane), silent: true, force: true });
            }, 350 + rttShift);
          }
          const checkIfPending = () => {
            const latest = S.sessions.get(sid) || s;
            if (hasOptimisticTurn(sid, optNonce) || (latest?.agent === 'dsh' && latest?.state === 'working')) {
              loadSessionOutput(latest, { silent: true });
            }
          };
          setTimeout(checkIfPending, 900 + rttShift);
          setTimeout(checkIfPending, 2600 + rttShift);
        } else {
          setTimeout(() => loadSessionOutput(S.sessions.get(sid) || s, { silent: true }), 450 + rttShift);
          setTimeout(() => loadSessionOutput(S.sessions.get(sid) || s, { silent: true }), 1500 + rttShift);
          setTimeout(() => loadSessionOutput(S.sessions.get(sid) || s, { silent: true }), 3000 + rttShift);
        }
      }
      return r;
    }, (r) => {
      if (!r || r.__inlineHandled) return null;
      if (r.status === 'delivered' || r.status === 'sent') {
        return { msg: L(`已发送：${deliveryText(r)}`, `Sent: ${deliveryText(r)}`), kind: 'ok' };
      }
      const reason = describeDeliveryIssue(r);
      if (r?.status === 'unconfirmed') {
        return { msg: L(`投递未确认（草稿已保留）：${reason}`, `Delivery unconfirmed (draft preserved): ${reason}`), kind: 'warn' };
      }
      if (r?.status === 'queued') {
        return { msg: L(`未能直接注入终端（草稿已保留）：${reason}`, `Not injected into terminal (draft preserved): ${reason}`), kind: 'warn' };
      }
      return { msg: L(`发送失败（草稿已保留）：${reason}`, `Send failed (draft preserved): ${reason}`), kind: 'err' };
    });
  };
  const syncTaMetrics = () => {
    const { minH } = composerHeightBounds(ta);
    lastTaLen = ta.value.length;
    lastTaHeight = parseInt(ta.style.height, 10) || minH;
  };
  let lastTaLen = 0;
  let lastTaHeight = 52;
  const fastAutoGrow = () => {
    const { minH, compactMaxH, maxH, expanded } = composerHeightBounds(ta);
    ta.style.maxHeight = `${maxH}px`;
    const val = ta.value;
    const len = val.length;
    const shrank = len < lastTaLen;
    lastTaLen = len;
    if (!shrank) {
      if (lastTaHeight > maxH) {
        ta.style.height = `${maxH}px`;
        lastTaHeight = maxH;
        ta._syncExpandBtn?.(ta.scrollHeight > compactMaxH + 4 || expanded, expanded);
        return;
      }
      if (lastTaHeight >= maxH) {
        ta._syncExpandBtn?.(ta.scrollHeight > compactMaxH + 4 || expanded, expanded);
        return;
      }
      const sh = ta.scrollHeight;
      if (sh <= ta.clientHeight) {
        ta._syncExpandBtn?.(sh > compactMaxH + 4 || expanded, expanded);
        return;
      }
      const nextH = Math.min(maxH, Math.max(minH, sh));
      if (nextH !== lastTaHeight) {
        ta.style.height = `${nextH}px`;
        lastTaHeight = nextH;
      }
      ta._syncExpandBtn?.(sh > compactMaxH + 4 || expanded, expanded);
      return;
    }
    if (lastTaHeight <= minH && !expanded) {
      ta._syncExpandBtn?.(false, false);
      return;
    }
    autoGrow(ta);
    lastTaHeight = parseInt(ta.style.height, 10) || minH;
  };
  let taComposing = false;
  ta.addEventListener('compositionstart', () => { taComposing = true; });
  ta.addEventListener('compositionupdate', () => { syncComposerSlashHighlight(comp); });
  ta.addEventListener('compositionend', () => {
    taComposing = false;
    syncComposerSlashHighlight(comp);
    updateFileSuggestFromInput(ta, comp.sid, { composing: false });
  });
  ta.addEventListener('scroll', () => { syncComposerBackdropScroll(comp); });
  ta.addEventListener('input', (e) => {
    if (comp.sid) UI.drafts.set(`ws:msg:${comp.sid}`, ta.value);
    saveComposerSelection(ta);
    fastAutoGrow();
    syncComposerSlashHighlight(comp);
    const isComp = taComposing || Boolean(e?.isComposing);
    if (comp.agent !== 'shell' && (UI.slash.open || /^\s*\//.test(ta.value))) {
      updateSlashFromInput(ta, comp.agent);
    }
    if (comp.agent !== 'shell' && !UI.slash.open) {
      updateFileSuggestFromInput(ta, comp.sid, { composing: isComp });
    }
  });
  ta.addEventListener('click', () => {
    saveComposerSelection(ta);
    if (comp.agent !== 'shell' && (UI.slash.open || /^\s*\//.test(ta.value))) {
      updateSlashFromInput(ta, comp.agent);
    }
    if (comp.agent !== 'shell' && !UI.slash.open) {
      updateFileSuggestFromInput(ta, comp.sid, { composing: taComposing });
    }
  });
  ta.addEventListener('keyup', (e) => {
    saveComposerSelection(ta);
    if (comp.agent !== 'shell' && ['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) {
      if (UI.slash.open || /^\s*\//.test(ta.value)) {
        updateSlashFromInput(ta, comp.agent);
      }
      if (!UI.slash.open) {
        updateFileSuggestFromInput(ta, comp.sid, { composing: taComposing || Boolean(e.isComposing) });
      }
    }
  });
  ta.addEventListener('mouseup', () => saveComposerSelection(ta));
  ta.addEventListener('select', () => saveComposerSelection(ta));
  ta.addEventListener('blur', () => saveComposerSelection(ta));
  ta.addEventListener('paste', (e) => {
    const cd = e.clipboardData;
    const range = [ta.selectionStart ?? ta.value.length, ta.selectionEnd ?? ta.value.length];
    if (cd) {
      const imgFiles = [];
      for (const it of [...(cd.items || [])]) {
        if (it.kind === 'file' && String(it.type || '').startsWith('image/')) {
          const f = it.getAsFile();
          if (f) imgFiles.push(f);
        }
      }
      if (!imgFiles.length && cd.files?.length) {
        for (const f of [...cd.files]) if (String(f.type || '').startsWith('image/')) imgFiles.push(f);
      }
      if (imgFiles.length) {
        e.preventDefault();
        uploadImageFiles(comp.sid, imgFiles, { range, focus: true });
        return;
      }
    }
    const txt = cd?.getData('text/plain') ?? '';
    if (!txt) return;
    const lines = txt.split(/\r?\n/).length;
    if (txt.length >= PASTE_CHAR_LIMIT || lines >= PASTE_LINE_LIMIT) {
      e.preventDefault();
      const sid = comp.sid;
      if (!sid) return;
      const item = attachFoldedPaste(sid, txt, { range, focus: true });
      if (item) toast(L(`已折叠为 ${item.token}（${item.lines} 行 · ${fmtBytes(item.bytes)}），发送时将按原位置展开`, `Folded into ${item.token} (${item.lines} lines · ${fmtBytes(item.bytes)}); will expand in place on send`), 'ok');
    }
  });
  ta.addEventListener('keydown', (e) => {
    if (handleFileSuggestKeydown(e)) return;
    if (UI.slash.open && UI.slash.items.length > 0) {
      const len = UI.slash.items.length;
      if (e.key === 'ArrowDown') { e.preventDefault(); UI.slash.idx = (UI.slash.idx + 1) % len; syncSlashActive(); return; }
      if (e.key === 'ArrowUp') { e.preventDefault(); UI.slash.idx = (UI.slash.idx - 1 + len) % len; syncSlashActive(); return; }
      if ((e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey && !e.metaKey && !e.ctrlKey)) && !e.isComposing) {
        e.preventDefault();
        applySlashItem(UI.slash.items[UI.slash.idx]);
        return;
      }
      if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); closeSlashMenu(); return; }
    }
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey) && !e.isComposing && e.keyCode !== 229) { e.preventDefault(); sendDirect(); }
  });
  const imgInput = h('input', {
    type: 'file',
    accept: 'image/*',
    multiple: true,
    class: 'ws-hidden',
    'aria-label': L('选择图片上传', 'Choose image to upload'),
    onchange: () => {
      if (imgInput.files?.length) uploadImageFiles(comp.sid, imgInput.files);
      imgInput.value = '';
    },
  });
  const slashBtn = h('button', {
    type: 'button',
    class: 'btn ghost sm comp-slash-btn',
    title: L('快捷命令（输入 /）', 'Quick commands (insert /)'),
    'aria-label': L('快捷命令', 'Quick commands'),
    onclick: () => {
      if (UI.slash.open) {
        closeSlashMenu();
        return;
      }
      if (comp.agent === 'shell') return;
      const val = ta.value || '';
      if (!/^\s*\//.test(val)) {
        const next = val ? `/${val}` : '/';
        ta.value = next;
        if (comp.sid) UI.drafts.set(`ws:msg:${comp.sid}`, next);
        autoGrow(ta);
        syncTaMetrics();
        ta.focus({ preventScroll: true });
        ta.setSelectionRange(1, 1);
        saveComposerSelection(ta);
      } else {
        const slashPos = val.indexOf('/') + 1;
        ta.focus({ preventScroll: true });
        ta.setSelectionRange(slashPos, slashPos);
        saveComposerSelection(ta);
      }
      updateSlashFromInput(ta, comp.agent);
    },
  }, '/');
  const imgBtn = h('button', {
    type: 'button',
    class: 'btn ghost sm comp-img-btn',
    title: L('上传图片或截图（支持粘贴与拖拽）', 'Upload image or screenshot (supports paste & drag-drop)'),
    onclick: () => imgInput.click(),
  }, L('图片', 'Image'));
  const escDeskLbl = span('comp-esc-desk', 'Esc');
  const escMobLbl = span('comp-esc-mob', 'Esc');
  const escBtn = h('button', {
    type: 'button',
    class: 'btn ghost sm comp-esc-btn ws-hidden',
    'aria-label': L('向终端发送 Esc', 'Send Esc to terminal'),
    title: L('向终端发送 Esc 键（中断生成 / 退出终端菜单或模式）', 'Send Esc key to terminal (interrupt / exit TUI menu or mode)'),
    onclick: () => {
      if (comp.sid) sendSessionKeyApi(comp.sid, 'Escape');
    },
  }, escDeskLbl, escMobLbl);
  const sendDeskLbl = span('comp-send-desk', L('发送', 'Send'));
  const sendBtn = h('button', {
    type: 'button',
    class: 'btn primary sm comp-send-btn',
    'aria-label': L('发送', 'Send'),
    onclick: sendDirect,
  }, sendDeskLbl, span('comp-send-mob', sendArrowIcon()));
  const expandIco = span('comp-expand-ico', '⤢');
  const expandLbl = span('comp-expand-lbl', L('展开', 'Expand'));
  const expandBtn = h('button', {
    type: 'button',
    class: 'btn ghost xs comp-expand-btn ws-hidden',
    'aria-expanded': 'false',
    title: L('展开输入框查看更多内容', 'Expand composer height'),
    'aria-label': L('展开输入框', 'Expand composer'),
    onclick: () => {
      UI.composerExpanded = !UI.composerExpanded;
      ta.style.height = 'auto';
      autoGrow(ta);
      syncTaMetrics();
      ta.focus({ preventScroll: true });
    },
  }, expandIco, expandLbl);
  const syncExpandBtn = (show, expanded) => {
    const visible = Boolean(show) && UI.composerMode === 'direct' && !ta.disabled;
    expandBtn.classList.toggle('ws-hidden', !visible);
    expandBtn.classList.toggle('is-expanded', Boolean(expanded));
    expandBtn.setAttribute('aria-expanded', expanded ? 'true' : 'false');
    expandIco.textContent = expanded ? '⤡' : '⤢';
    expandLbl.textContent = expanded ? L('收起', 'Collapse') : L('展开', 'Expand');
    const lbl = expanded ? L('收起输入框', 'Collapse composer') : L('展开输入框', 'Expand composer');
    expandBtn.title = expanded ? L('收起输入框恢复紧凑高度', 'Collapse composer to compact height') : L('展开输入框查看更多内容', 'Expand composer height');
    expandBtn.setAttribute('aria-label', lbl);
  };
  ta._syncExpandBtn = syncExpandBtn;
  const mobMoreBtn = h('button', {
    type: 'button',
    class: 'btn ghost sm comp-mob-more-btn',
    'aria-label': L('更多输入工具', 'More composer tools'),
    'aria-expanded': 'false',
    title: L('命令 / 图片 / 协作模式', 'Commands / Image / Pipelines'),
    onclick: () => {
      UI.mobileComposerToolsOpen = !UI.mobileComposerToolsOpen;
      APP.rerender();
    },
  }, plusIcon());
  const mobToolSlash = h('button', {
    type: 'button',
    class: 'btn ghost xs',
    onclick: () => {
      UI.mobileComposerToolsOpen = false;
      slashBtn.click();
    },
  }, L('/ 命令', '/ Cmd'));
  const mobToolImg = h('button', {
    type: 'button',
    class: 'btn ghost xs',
    onclick: () => {
      UI.mobileComposerToolsOpen = false;
      imgInput.click();
    },
  }, L('图片', 'Image'));
  const mobToolFeature = h('button', {
    type: 'button',
    class: 'btn ghost xs',
    onclick: () => {
      UI.mobileComposerToolsOpen = false;
      UI.composerMode = 'feature';
      APP.rerender();
    },
  }, L('新功能协作', 'Feature'));
  const mobToolDebug = h('button', {
    type: 'button',
    class: 'btn ghost xs',
    onclick: () => {
      UI.mobileComposerToolsOpen = false;
      UI.composerMode = 'debug';
      APP.rerender();
    },
  }, L('两速查错', 'Debug'));
  const mobToolEsc = h('button', {
    type: 'button',
    class: 'btn ghost xs ws-hidden',
    onclick: () => {
      UI.mobileComposerToolsOpen = false;
      if (comp.sid) sendSessionKeyApi(comp.sid, 'Escape');
      APP.rerender();
    },
  }, L('发送 Esc', 'Send Esc'));
  const mobToolsBar = h('div', { class: 'comp-mob-tools ws-hidden' }, mobToolEsc, mobToolSlash, mobToolImg, mobToolFeature, mobToolDebug);
  const backdrop = h('div', { class: 'composer-backdrop', 'aria-hidden': 'true' });
  const taWrap = h('div', { class: 'composer-ta-wrap' }, backdrop, ta);
  const sideCol = h('div', { class: 'composer-side-col' },
    expandBtn,
    h('div', { class: 'composer-actions' }, imgInput, slashBtn, escBtn, imgBtn, sendBtn));
  const directRow = h('div', { class: 'composer-direct-row' }, mobMoreBtn, taWrap, sideCol);
  const pipeSlot = h('div', { class: 'stack-sm ws-hidden' });
  const readonlyHint = h('div', { class: 'comp-readonly ws-hidden' });
  const suspendBanner = h('div', { class: 'comp-suspend-banner ws-hidden' });
  const card = h('div', { class: 'composer-card' }, slashEl, fileSuggestEl, readonlyHint, suspendBanner, modeBar, deliveryAlertEl, attachBar, mobToolsBar, directRow, pipeSlot);
  let dragDepth = 0;
  card.addEventListener('dragenter', (e) => {
    if (UI.composerMode !== 'direct' || !e.dataTransfer?.types?.includes('Files')) return;
    e.preventDefault();
    dragDepth++;
    card.classList.add('is-dragover');
  });
  card.addEventListener('dragover', (e) => {
    if (UI.composerMode !== 'direct' || !e.dataTransfer?.types?.includes('Files')) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  });
  card.addEventListener('dragleave', () => {
    dragDepth = Math.max(0, dragDepth - 1);
    if (!dragDepth) card.classList.remove('is-dragover');
  });
  card.addEventListener('drop', (e) => {
    dragDepth = 0;
    card.classList.remove('is-dragover');
    if (UI.composerMode !== 'direct') return;
    const imgs = [...(e.dataTransfer?.files || [])].filter((f) => String(f.type || '').startsWith('image/'));
    if (imgs.length) {
      e.preventDefault();
      uploadImageFiles(comp.sid, imgs);
    }
  });
  const promptBarSlot = h('div', { class: 'prompt-dock-wrap ws-hidden' });
  const dock = h('div', { class: 'composer-dock' }, card);
  const comp = { dock, card, slashEl, fileSuggestEl, readonlyHint, suspendBanner, modeBar, modeBtns, modeHint, deliveryAlertEl, renderDeliveryAlert, attachBar, mobToolsBar, mobMoreBtn, mobToolEsc, mobToolSlash, mobToolImg, mobToolFeature, mobToolDebug, directRow, taWrap, backdrop, ta, slashBtn, escBtn, escDeskLbl, escMobLbl, imgBtn, sendBtn, sendDeskLbl, expandBtn, syncExpandBtn, pipeSlot, sid: null, agent: null, hostId: 'local', lastSel: null, hintState: null, activeSlashMatch: null, syncTaMetrics, syncSlashHighlight: () => syncComposerSlashHighlight(comp) };
  ta._syncSlashHighlight = comp.syncSlashHighlight;
  const convCol = h('div', { class: 'ws-conv-col' }, cornerDock, chatStage, promptBarSlot, dock);
  if (typeof ResizeObserver === 'function') {
    new ResizeObserver(() => syncComposerBackdropScroll(comp)).observe(ta);
    let lastVpH = 0;
    let lastVpW = 0;
    let lastDockH = 0;
    new ResizeObserver(() => {
      const curH = vp.clientHeight;
      const curW = vp.clientWidth;
      const curDockH = dock.offsetHeight;
      if (curH <= 0 || curW <= 0) {
        lastVpH = 0;
        lastVpW = 0;
        lastDockH = 0;
        return;
      }
      if (lastVpH > 0 && Math.abs(curW - lastVpW) <= 1 && curH !== lastVpH) {
        const shrink = lastVpH - curH;
        const dockDelta = lastDockH > 0 ? Math.max(0, curDockH - lastDockH) : 0;
        if (shrink > 0 && !isJumpActive()) {
          const oldDist = vp.scrollHeight - vp.scrollTop - lastVpH;
          const maxScroll = Math.max(0, vp.scrollHeight - curH);
          if (oldDist <= 140) {
            vp.scrollTop = oldDist <= 4 ? maxScroll : Math.min(maxScroll, vp.scrollTop + shrink);
          } else if (dockDelta > 0 && vp.scrollTop > 8) {
            vp.scrollTop = Math.min(maxScroll, vp.scrollTop + Math.min(shrink, dockDelta));
          }
        }
        syncScrollLatestBtn(vp);
      }
      lastVpH = curH;
      lastVpW = curW;
      lastDockH = curDockH;
    }).observe(vp);
    let lastConvH = 0;
    new ResizeObserver(() => {
      const curConvH = convCol.clientHeight;
      if (curConvH > 0 && curConvH !== lastConvH) {
        lastConvH = curConvH;
        if (UI.composerMode === 'direct' && !ta.disabled && ta.offsetParent !== null) {
          autoGrow(ta);
          syncTaMetrics();
        }
      }
    }).observe(convCol);
  }
  const bodySplit = h('div', { class: 'ws-body-split' }, convCol);
  const emptyMain = emptyState(L('选择一个会话开始对话', 'Select a Session to Start'), L('从左侧点击任意正在运行的 tmux / Zellij 会话，即可查看实时终端并直接发送指令。', 'Pick any running tmux or Zellij session on the left to inspect output and send messages.'),
    h('div', { class: 'row', style: 'justify-content:center;margin-top:4px' },
      btn(L('打开会话列表', 'Browse Sessions'), { cls: 'ws-empty-side-btn', onclick: () => { UI.mobileSessionsOpen = true; APP.rerender(); } }),
      btn(L('新建交互会话', 'New Session'), { cls: 'primary', onclick: () => APP.openSpawnModal() })));
  emptyMain.classList.add('ws-hidden');
  const main = h('section', { class: 'ws-main' }, headEl, crumbEl, bodySplit, emptyMain);
  const sideResizer = h('div', {
    class: 'ws-side-resizer',
    role: 'separator',
    tabindex: '0',
    'aria-orientation': 'vertical',
    'aria-label': L('拖动调整左侧会话栏宽度（双击恢复默认）', 'Drag to resize sessions sidebar (double-click to reset)'),
    title: L('拖动调整宽度 · 双击恢复默认', 'Drag to resize · Double-click to reset'),
  });
  const grid = h('div', { class: 'ws-grid' }, sideBackdrop, sidebar, sideResizer, main);

  let savedW = null;
  try {
    const raw = localStorage.getItem(SIDEBAR_WIDTH_KEY);
    if (raw != null && raw.trim() !== '') {
      const parsed = Number(raw);
      if (Number.isFinite(parsed) && parsed > 0) savedW = parsed;
    }
  } catch { /* ignore */ }
  let currentW = clampSidebarWidth(savedW);
  const applySidebarWidth = (w, { persist = false } = {}) => {
    const defW = sidebarDefaultWidth();
    const maxW = sidebarMaxWidth();
    const clamped = clampSidebarWidth(w);
    currentW = clamped;
    grid.style.setProperty('--ws-side-w', `${clamped}px`);
    sideResizer.setAttribute('aria-valuemin', String(SIDEBAR_MIN_W));
    sideResizer.setAttribute('aria-valuemax', String(maxW));
    sideResizer.setAttribute('aria-valuenow', String(clamped));
    if (persist) {
      if (w == null || clamped === defW) {
        savedW = null;
        try { localStorage.removeItem(SIDEBAR_WIDTH_KEY); } catch { /* ignore */ }
      } else {
        savedW = clamped;
        try { localStorage.setItem(SIDEBAR_WIDTH_KEY, String(clamped)); } catch { /* ignore */ }
      }
    }
    return clamped;
  };
  applySidebarWidth(savedW, { persist: false });

  let dragCleanup = null;
  sideResizer.addEventListener('pointerdown', (e) => {
    if (e.button !== 0 || currentViewportWidth() <= 960) return;
    if (dragCleanup) dragCleanup(false);
    e.preventDefault();
    const startX = e.clientX;
    const startW = currentW;
    const pointerId = e.pointerId;
    let active = true;
    grid.classList.add('is-resizing');
    document.body.classList.add('is-col-resizing');
    try { sideResizer.setPointerCapture(pointerId); } catch { /* ignore */ }
    const onMove = (ev) => {
      if (!active) return;
      const z = windowZoomFactor();
      applySidebarWidth(startW + (ev.clientX - startX) / z, { persist: false });
    };
    const cleanup = (persist = true) => {
      if (!active) return;
      active = false;
      dragCleanup = null;
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onEnd);
      window.removeEventListener('pointercancel', onEnd);
      grid.classList.remove('is-resizing');
      document.body.classList.remove('is-col-resizing');
      try {
        if (sideResizer.hasPointerCapture?.(pointerId)) sideResizer.releasePointerCapture(pointerId);
      } catch { /* ignore */ }
      if (persist) applySidebarWidth(currentW, { persist: true });
    };
    const onEnd = () => cleanup(true);
    dragCleanup = cleanup;
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onEnd);
    window.addEventListener('pointercancel', onEnd);
  });
  sideResizer.addEventListener('dblclick', (e) => {
    if (currentViewportWidth() <= 960) return;
    e.preventDefault();
    applySidebarWidth(null, { persist: true });
  });
  sideResizer.addEventListener('keydown', (e) => {
    if (currentViewportWidth() <= 960) return;
    const step = e.shiftKey ? 40 : 16;
    if (e.key === 'ArrowLeft') {
      e.preventDefault();
      applySidebarWidth(currentW - step, { persist: true });
    } else if (e.key === 'ArrowRight') {
      e.preventDefault();
      applySidebarWidth(currentW + step, { persist: true });
    } else if (e.key === 'Home' || e.key === 'Enter') {
      e.preventDefault();
      applySidebarWidth(null, { persist: true });
    }
  });
  if (typeof window !== 'undefined' && window.addEventListener) {
    let lastWasMob = window.innerWidth <= 768;
    window.addEventListener('resize', () => {
      if (!grid.isConnected) return;
      applySidebarWidth(savedW, { persist: false });
      const nowMob = window.innerWidth <= 768;
      if (nowMob !== lastWasMob) {
        lastWasMob = nowMob;
        APP.schedule();
      }
    }, { passive: true });
  }

  const errSlot = h('div', { class: 'ws-hidden', style: 'padding:10px 16px 0' });
  return {
    errSlot,
    grid,
    sideResizer,
    syncSidebarWidth: () => applySidebarWidth(savedW, { persist: false }),
    sideCount,
    sideSearch,
    searchModeToggle,
    sideToggleSlot,
    sideFtCtaSlot,
    sideChips,
    sideSuspBtn,
    sideShowEnded,
    sideList,
    headEl,
    mobDocsBtn: null,
    mobOutlineBtn: null,
    crumbEl,
    bodySplit,
    convCol,
    cornerDock,
    reopenBtn,
    docsFloatSlot,
    vp,
    latestBtn,
    promptBarSlot,
    emptyMain,
    comp,
    rail: null,
    railSig: '',
    floatSig: '',
    promptBarSig: '',
    errBannerSig: '',
    sideHostMap: new Map(),
    sideGroupMap: new Map(),
    sideItemMap: new Map(),
    sideSubMap: new Map(),
    sideEmptyKey: '',
    toggleSig: '',
    chipsSig: '',
    headSig: '',
    telSig: '',
    crumbSig: '',
    pipeSig: '',
    wasMobileSideOpen: false,
  };
}

export function mountOrPatchWorkspace(el) {
  if (!UI.wsShell) UI.wsShell = createWorkspaceShell();
  const W = UI.wsShell;
  if (W.grid.parentNode !== el) {
    el.replaceChildren(W.errSlot, W.grid);
    W.syncSidebarWidth?.();
  }
  const errBannerSig = S.loadError ? `${S.loadError}:${getLang()}` : '';
  if (W.errBannerSig !== errBannerSig) {
    W.errBannerSig = errBannerSig;
    if (S.loadError) {
      W.errSlot.classList.remove('ws-hidden');
      W.errSlot.replaceChildren(errorBanner(L(`状态同步异常：${S.loadError}`, `State sync error: ${S.loadError}`), L('重试同步', 'Retry sync'), loadAll));
    } else {
      W.errSlot.classList.add('ws-hidden');
      W.errSlot.replaceChildren();
    }
  }
  patchWorkspace(W);
}

export function patchWorkspace(W) {
  const active = currentSession();
  const lang = getLang();
  const isMobSideHidden = typeof window !== 'undefined' && window.innerWidth <= 960 && !UI.mobileSessionsOpen;
  const sideHidden = Boolean((UI.focusMode && active) || isMobSideHidden);
  const isSideOpen = Boolean(UI.mobileSessionsOpen) && !UI.focusMode;
  W.grid.classList.toggle('is-side-open', isSideOpen);

  if (sideHidden) {
    W.sideDirty = true;
    W.wasMobileSideOpen = false;
  } else {
    W.sideDirty = false;
    const roots = rootSessions().filter((s) => UI.showEnded || s.state !== 'ended');
    const q = draft('ws:filter').trim().toLowerCase();
    const hayOf = (s) => {
      const grp = sessionDisplayGrouping(s);
      return [
        hostOf(s), hostDisplayName(hostOf(s), s), grp.displayHostId, grp.displayGroup,
        grp.sync?.local_path || '', grp.sync?.remote_path || '',
        s.tmux_label, s.tmux_target,
        s.pane, sessionAgentId(s), s.model, s.git_root, s.cwd, s.last_message, s.session_id,
      ].join(' ').toLowerCase();
    };
    const match = (s) => (!UI.agentFilter || sessionAgentId(s) === UI.agentFilter)
      && (!q || hayOf(s).includes(q) || subagentsOf(s.session_id).some((c) => hayOf(c).includes(q)));
    const shown = roots.filter(match);

    // Build Host -> Mux Session Group hierarchy.
    const hostOrder = [];
    const hostMap = new Map();
    const ensureHostBucket = (hid) => {
      if (!hostMap.has(hid)) {
        hostMap.set(hid, { id: hid, groups: new Map(), total: 0 });
        hostOrder.push(hid);
      }
      return hostMap.get(hid);
    };
    // Include all known hosts (so degraded/empty remote hosts stay visible & renameable).
    for (const hRec of S.hosts.values()) {
      if (!q || hRec.id.toLowerCase().includes(q) || (hRec.display_name || '').toLowerCase().includes(q)) {
        if (S.hosts.size > 1 || hRec.id === 'local') ensureHostBucket(hRec.id);
      }
    }
    for (const bk of S.hostBackups.values()) {
      if (bk?.reboot_restore_recommended && (!q || bk.host_id.toLowerCase().includes(q) || (bk.display_name || '').toLowerCase().includes(q))) {
        ensureHostBucket(bk.host_id);
      }
    }
    for (const s of shown) {
      const grp = sessionDisplayGrouping(s);
      const hid = grp.displayHostId;
      const hb = ensureHostBucket(hid);
      const g = grp.displayGroup;
      if (!hb.groups.has(g)) hb.groups.set(g, []);
      hb.groups.get(g).push(s);
      hb.total++;
    }
    if (!q && !UI.agentFilter) {
      for (const hb of hostMap.values()) {
        const hStatus = S.hosts.get(hb.id)?.status || 'online';
        if ((hb.id === 'local' || hStatus !== 'offline' || hb.total > 0) && !hb.groups.has(AGENT_AUTO_TMUX_SESSION)) {
          hb.groups.set(AGENT_AUTO_TMUX_SESSION, []);
        }
      }
    }
    hostOrder.sort((a, b) => {
      if (a === 'local') return -1;
      if (b === 'local') return 1;
      return a.localeCompare(b);
    });

    const isHiddenPred = Boolean(active && !active.is_subagent && active.state === 'suspended' && active.rollover_to && !UI.showEnded);
    const activeRootId = active?.is_subagent && active.parent_session_id
      ? active.parent_session_id
      : (isHiddenPred ? (resolveRolloverChainHead(active).targetId || active.session_id) : active?.session_id);
    const allCollapseKeys = [];
    for (const hid of hostOrder) {
      const hb = hostMap.get(hid);
      for (const [g, list] of hb.groups.entries()) {
        const cKey = hid === 'local' ? g : `${hid}:${g}`;
        allCollapseKeys.push({ cKey, g, list });
      }
    }
    if (!UI.groupsInited && allCollapseKeys.length >= 3) {
      UI.groupsInited = true;
      for (const { cKey, g, list } of allCollapseKeys) {
        if (g === NON_TMUX_GROUP) { UI.collapsedGroups.add(cKey); continue; }
        const hasSel = list.some((s) => s.session_id === activeRootId);
        const hasBusy = list.some((s) => ['working', 'needs_permission', 'needs_input', 'error'].includes(s.state));
        if (!hasSel && !hasBusy) UI.collapsedGroups.add(cKey);
      }
      saveCollapsedGroups();
    }
    if (isSideOpen && !W.wasMobileSideOpen) {
      prefetchTopMobileSessions(shown);
    }
    W.wasMobileSideOpen = isSideOpen;

    const allGroupsCollapsed = allCollapseKeys.length > 0 && allCollapseKeys.every(({ cKey }) => UI.collapsedGroups.has(cKey));
    const allHostsCollapsed = hostOrder.length > 0 && hostOrder.every((hid) => UI.collapsedHosts.has(hid));
    const allCollapsed = allGroupsCollapsed || allHostsCollapsed;
    const toggleAllGroups = () => {
      if (allCollapsed) {
        UI.collapsedGroups.clear();
        UI.collapsedHosts.clear();
        saveCollapsedHosts();
        try { localStorage.setItem(NON_TMUX_OPEN_KEY, '1'); } catch { /* ignore */ }
      } else {
        allCollapseKeys.forEach(({ cKey }) => UI.collapsedGroups.add(cKey));
        try { localStorage.setItem(NON_TMUX_OPEN_KEY, '0'); } catch { /* ignore */ }
      }
      saveCollapsedGroups();
      APP.rerender();
    };

    const isFullTextMode = getSidebarSearchMode() === 'fulltext';
    syncSearchModeUi(W);
    syncNameModeCtaSlot(W, draft('ws:filter'));
    if (!isFullTextMode) {
      const shownCountStr = String(shown.length);
      if (W.sideCount.textContent !== shownCountStr) W.sideCount.textContent = shownCountStr;
    }
    if (document.activeElement !== W.sideSearch && W.sideSearch.value !== draft('ws:filter')) W.sideSearch.value = draft('ws:filter');
    if (W.sideShowEnded.checked !== UI.showEnded) W.sideShowEnded.checked = UI.showEnded;

    const showToggleAll = !isFullTextMode && (allCollapseKeys.length > 1 || UI.collapsedHosts.size > 0);
    const toggleSig = `${showToggleAll ? 1 : 0}:${allCollapsed ? 1 : 0}:${lang}`;
    if (W.toggleSig !== toggleSig) {
      W.toggleSig = toggleSig;
      W.sideToggleSlot.replaceChildren(showToggleAll ? btn(allCollapsed ? L('全部展开', 'Expand all') : L('全部收起', 'Collapse all'), { cls: 'ghost xs', onclick: toggleAllGroups }) : '');
    }

    const visibleHostBlocks = hostOrder
      .map((hid) => hostMap.get(hid))
      .filter((hb) => hb.total > 0 || (S.hosts.size > 1 && S.hosts.has(hb.id)) || Boolean(S.hostBackups.get(hb.id)?.reboot_restore_recommended));

    let suspGroupCount = 0;
    let suspGroupSessions = 0;
    for (const hb of visibleHostBlocks) {
      for (const list of hb.groups.values()) {
        if (list.length > 0 && list.every((s) => s.state === 'suspended')) {
          suspGroupCount++;
          suspGroupSessions += list.length;
        }
      }
    }
    const suspBtnHidden = isFullTextMode || Boolean(q) || suspGroupCount === 0;
    const suspBtnSig = `${suspBtnHidden ? 0 : 1}:${UI.showAllSuspended ? 1 : 0}:${suspGroupCount}:${suspGroupSessions}:${lang}`;
    if (W.suspBtnSig !== suspBtnSig) {
      W.suspBtnSig = suspBtnSig;
      W.sideSuspBtn.classList.toggle('ws-hidden', suspBtnHidden);
      if (!suspBtnHidden) {
        const wantCls = `chip ws-susp-mode-btn${UI.showAllSuspended ? ' on' : ''}`;
        if (W.sideSuspBtn.className !== wantCls) W.sideSuspBtn.className = wantCls;
        const lbl = UI.showAllSuspended
          ? L(`折叠休眠组 (${suspGroupCount})`, `Fold susp (${suspGroupCount})`)
          : L(`已休眠组 ${suspGroupCount}`, `Susp groups ${suspGroupCount}`);
        if (W.sideSuspBtn.textContent !== lbl) W.sideSuspBtn.textContent = lbl;
        const tip = UI.showAllSuspended
          ? L(`正在展开全部 ${suspGroupCount} 个全休眠分组，点击恢复默认折叠`, `Showing all ${suspGroupCount} all-suspended groups; click to fold`)
          : L(`已折叠 ${suspGroupCount} 个全休眠分组（共 ${suspGroupSessions} 会话），点击展开`, `${suspGroupCount} all-suspended groups (${suspGroupSessions} sessions) folded; click to expand`);
        if (W.sideSuspBtn.title !== tip) W.sideSuspBtn.title = tip;
      }
    }

    const activeCustomIds = [...new Set([
      ...roots.filter((s) => s.custom_agent).map((s) => s.custom_agent),
      ...(UI.agentFilter && !AGENTS.includes(UI.agentFilter) && UI.agentFilter !== 'shell' ? [UI.agentFilter] : []),
    ])];
    const baseFilterAgents = [...AGENTS, ...activeCustomIds];
    const filterAgents = (roots.some((s) => s.agent === 'shell') || UI.agentFilter === 'shell') ? [...baseFilterAgents, 'shell'] : baseFilterAgents;
    const chipsSig = `${filterAgents.join(',')}|${UI.agentFilter}|${lang}`;
    if (W.chipsSig !== chipsSig) {
      W.chipsSig = chipsSig;
      W.sideChips.replaceChildren(...['', ...filterAgents].map((a) => h('button', {
        type: 'button',
        class: `chip${UI.agentFilter === a ? ' on' : ''}`,
        onclick: () => { UI.agentFilter = a; APP.schedule(); },
      }, a ? (customAgentSpec(a)?.display_name || a) : L('全部', 'All'))));
    }

    // Reuse memoized active multi-pane tmux windows from getDerivedSessions() cache.
    const splitWindowKeys = getSplitWindowKeys();

    // Keyed in-place reconciliation keeps existing sidebar nodes attached across live SSE ticks,
    // preventing :hover drops and close-button / title-ellipsis flicker.
    if (isFullTextMode) {
      W.sideEmptyKey = '';
      patchSidebarFullTextResults(W, draft('ws:filter'));
    } else {
      if (W.sideList.dataset.ftMode === '1') {
        delete W.sideList.dataset.ftMode;
        W.sideEmptyKey = '';
        W.sideList.replaceChildren();
      }
      const curId = active?.session_id || '';
      const prevSideTop = W.sideList.scrollTop;
      const seenHostIds = new Set();
      const seenGroupKeys = new Set();
      const seenItemIds = new Set();
      const seenSubIds = new Set();
      const hasRebootBannerHost = visibleHostBlocks.some((hb) => S.hostBackups.get(hb.id)?.reboot_restore_recommended);
      const localHasSnap = Boolean(S.hostBackups.get('local')?.has_snapshot);
      if (!shown.length && S.hosts.size <= 1 && !hasRebootBannerHost) {
        const emptyKey = `${lang}:${roots.length ? 1 : 0}:${localHasSnap ? 1 : 0}`;
        if (W.sideEmptyKey !== emptyKey || W.sideList.firstChild?.className !== 'empty-state') {
          W.sideEmptyKey = emptyKey;
          W.sideList.replaceChildren(emptyState(
            roots.length ? L('没有匹配的会话', 'No Matching Sessions') : L('暂未发现活跃会话', 'No Active Sessions Found'),
            roots.length ? L('尝试清空搜索关键词、切换「全文」搜索或切换 Agent 过滤条件。', 'Try clearing the query, switching to Full-text search, or changing the Agent filter.') : L('启动中的 tmux / Zellij 会话会自动同步到这里，也可直接新建一个交互会话。', 'Active tmux / Zellij sessions sync here automatically, or click below to create one.'),
            !roots.length ? h('div', { class: 'row', style: 'justify-content:center;gap:8px;flex-wrap:wrap' },
              btn(L('新建交互会话', 'New Session'), { cls: 'primary sm', onclick: () => APP.openSpawnModal() }),
              localHasSnap ? btn(L('快照恢复', 'Backup & Restore'), { cls: 'sm', onclick: () => APP.openBackupModal('local') }) : null) : null,
          ));
        }
      } else {
        W.sideEmptyKey = '';
        const hostEls = visibleHostBlocks.map((hb) => reconcileSidebarHost(
          W, hb, q, activeRootId, curId, splitWindowKeys, lang,
          seenHostIds, seenGroupKeys, seenItemIds, seenSubIds,
        ));
        reconcileKeyed(W.sideList, hostEls);
      }
      for (const k of W.sideHostMap.keys()) if (!seenHostIds.has(k)) W.sideHostMap.delete(k);
      for (const k of W.sideGroupMap.keys()) if (!seenGroupKeys.has(k)) W.sideGroupMap.delete(k);
      for (const k of W.sideItemMap.keys()) if (!seenItemIds.has(k)) W.sideItemMap.delete(k);
      for (const k of W.sideSubMap.keys()) if (!seenSubIds.has(k)) W.sideSubMap.delete(k);
      if (W.sideList.scrollTop !== prevSideTop) W.sideList.scrollTop = prevSideTop;
    }
  }

  if (!active) {
    W.headEl.classList.add('ws-hidden');
    W.crumbEl.classList.add('ws-hidden');
    W.bodySplit.classList.add('ws-hidden');
    W.emptyMain.classList.remove('ws-hidden');
    syncInteractivePromptBar(W, null);
    return;
  }
  W.headEl.classList.remove('ws-hidden');
  W.bodySplit.classList.remove('ws-hidden');
  W.emptyMain.classList.add('ws-hidden');
  const s = active;
  const dir = s.git_root || s.cwd || '';
  const meLabel = modelEffortLabel(s.model, s.effort);
  const modelDisp = sessionModelDisplay(s);
  const canSwitchModel = canSwitchSessionModel(s);
  const orchSig = s.agy_orchestrator
    ? `${s.agy_orchestrator.planner_model || ''}:${s.agy_orchestrator.planner_effort || ''}->${s.agy_orchestrator.executor_model || ''}:${s.agy_orchestrator.executor_effort || ''}`
    : '';
  const paneBadge = paneDisplayId(s);
  const activeGrp = sessionDisplayGrouping(s);
  const headHostId = hostOf(s);
  const isWorkspaceBoundRemote = activeGrp.isWorkspaceBound && activeGrp.displayHostId !== activeGrp.computeHostId;
  const showMobHost = isRemoteHost(headHostId);
  const headHostLabel = showMobHost ? hostDisplayName(headHostId, s) : '';
  const headHostChipLabel = isWorkspaceBoundRemote ? `⚡ ${headHostLabel}` : headHostLabel;
  const wsTitleExtra = activeGrp.sync?.local_path ? `${hostDisplayName(activeGrp.displayHostId)}:${activeGrp.sync.local_path}` : '';
  const parent = s.is_subagent && s.parent_session_id ? S.sessions.get(s.parent_session_id) : null;
  const displayTitle = s.is_subagent ? subagentDisplayName(s) : sessionWindowTitle(s);
  const fullHoverTitle = sessionHoverFullTitle(s) || displayTitle;
  const headTitleTip = [fullHoverTitle, s.tmux_target].filter(Boolean).join(' · ');
  const titleTip = [fullHoverTitle, wsTitleExtra, hostDisplayName(headHostId, s), dir, s.tmux_target, paneBadge, modelDisp.label || meLabel].filter(Boolean).join(' · ');
  const isShell = s.agent === 'shell';
  const effectiveMode = isShell ? 'raw' : UI.outputMode;
  const canSusp = canSuspendSession(s);
  const canWake = canResumeSession(s);
  const suspBusy = UI.busy.has(`suspend:${s.session_id}`);
  const wakeBusy = UI.busy.has(`resume:${s.session_id}`);
  const sessionSyncs = S.sync?.available === true ? syncsForSession(s.session_id) : [];
  const primarySync = sessionSyncs[0] || null;
  const syncHeadSig = primarySync
    ? `${primarySync.id}:${primarySync.status}:${primarySync.paused ? 1 : 0}:${primarySync.paused_by_suspend ? 1 : 0}:${primarySync.conflicts_count || 0}:${primarySync.last_error || ''}:${sessionSyncs.length}`
    : '';
  const focusConn = UI.focusMode ? connState() : 'live';
  const lineageSig = computeSessionLineageSig(s);
  const canRollover = canRolloverSession(s);
  const headBaseSig = `${s.session_id}|${displayTitle}|${fullHoverTitle}|${paneBadge}|${s.agent}|${muxKindOf(s)}|${modelDisp.label}|${s.service_tier || ''}|${orchSig}|${canSwitchModel ? 1 : 0}|${s.state}|${effectiveMode}|${headHostLabel}|${titleTip}|${canSusp ? 1 : 0}|${canWake ? 1 : 0}|${suspBusy ? 1 : 0}|${wakeBusy ? 1 : 0}|${canRollover ? 1 : 0}|${lineageSig}|${syncHeadSig}|fm:${UI.focusMode ? 1 : 0}|fc:${focusConn}|${lang}`;
  const nextTelSig = telemetrySigOf(s);
  if (W.headSig !== headBaseSig) {
    W.headSig = headBaseSig;
    W.telSig = nextTelSig;
    const viewToggle = isShell
      ? h('div', { class: 'view-seg', role: 'tablist', 'aria-label': L('显示模式', 'Display mode') },
        h('button', { type: 'button', role: 'tab', class: 'on', onclick: () => { if (s.pane) loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: false }); } }, L('终端', 'Terminal')))
      : h('div', { class: 'view-seg', role: 'tablist', 'aria-label': L('显示模式', 'Display mode') },
        h('button', { type: 'button', role: 'tab', class: UI.outputMode === 'reading' ? 'on' : '', onclick: () => { UI.outputMode = 'reading'; APP.rerender(); } }, L('阅读', 'Reading')),
        h('button', { type: 'button', role: 'tab', class: UI.outputMode === 'raw' ? 'on' : '', onclick: () => { UI.outputMode = 'raw'; if (s.pane) loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: true }); APP.rerender(); } }, L('终端', 'Terminal')));
    const mobMenuBtn = h('button', {
      type: 'button',
      class: 'ws-mob-menu-btn',
      'aria-label': L('打开会话列表', 'Open sessions list'),
      title: L('打开会话列表', 'Open sessions list'),
      onclick: () => { UI.mobileSessionsOpen = !UI.mobileSessionsOpen; APP.rerender(); },
    }, menuDrawerIcon());
    const mobPctVal = ctxPctOf(s.metrics);
    const mobTitleBtn = h('button', {
      type: 'button',
      class: 'ws-head-mob-title',
      'aria-label': UI.focusMode ? L(`会话详情：${displayTitle}`, `Session details: ${displayTitle}`) : L(`切换会话：${displayTitle}`, `Switch session: ${displayTitle}`),
      title: titleTip,
      onclick: () => {
        if (UI.focusMode) APP.openDrawer('session', { sessionId: s.session_id });
        else { UI.mobileSessionsOpen = true; APP.rerender(); }
      },
    },
    h('span', { class: 'ws-mob-title-row' },
      h('i', { class: `dot dot-${s.state}` }),
      h('span', { class: 'ws-mob-title-name trunc', title: headTitleTip }, displayTitle)),
    h('span', { class: 'ws-mob-sub-row' },
      span(`ws-mob-agent a-${s.custom_agent ? 'custom' : (s.agent || 'x')}`, s.custom_agent ? agentDisplayName(s) : (s.agent || '?')),
      buildMobCtxEl(s),
      showMobHost ? h('span', { class: `ws-mob-host trunc${isWorkspaceBoundRemote ? ' is-compute' : ''}` }, headHostChipLabel) : null,
      mobPctVal == null && !showMobHost ? h('span', { class: 'trunc' }, stateText(s.state)) : null));
    const mobDocsBtn = h('button', {
      type: 'button',
      class: 'btn sm ws-docs-mob-btn ws-hidden',
      'aria-label': L('关联文档', 'Linked docs'),
      title: L('关联文档', 'Linked docs'),
      onclick: () => APP.openDrawer('docs', { sessionId: s.session_id }),
    }, docsStackIconSvg(15), span('ws-docs-cnt tabular', '0'));
    W.mobDocsBtn = mobDocsBtn;
    const mobOutlineBtn = h('button', {
      type: 'button',
      class: 'btn sm ws-outline-mob-btn ws-hidden',
      'aria-label': L('打开提问目录', 'Open prompt outline'),
      title: L('提问目录', 'Prompt outline'),
      onclick: () => APP.openDrawer('outline', { sessionId: s.session_id }),
    }, outlineListIcon(), span('ws-outline-cnt tabular', '0'));
    W.mobOutlineBtn = mobOutlineBtn;
    const mobModeBtn = isShell
      ? h('button', {
        type: 'button',
        class: 'btn sm on ws-mob-mode-btn',
        'aria-label': L('刷新终端视图', 'Refresh terminal view'),
        title: L('刷新终端', 'Refresh terminal'),
        onclick: () => { if (s.pane) loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: false }); },
      }, modeSwitchIcon(true), span('ws-mode-txt', L('终端', 'Term')))
      : h('button', {
        type: 'button',
        class: `btn sm ws-mob-mode-btn${effectiveMode === 'raw' ? ' on' : ''}`,
        'aria-label': effectiveMode === 'reading' ? L('切换到原始终端视图', 'Switch to raw terminal view') : L('切换回阅读视图', 'Switch back to reading view'),
        title: effectiveMode === 'reading' ? L('切换到原始终端', 'Switch to raw terminal') : L('切回阅读视图', 'Switch to reading view'),
        onclick: () => {
          if (UI.outputMode === 'reading') {
            UI.outputMode = 'raw';
            if (s.pane) loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: true });
          } else {
            UI.outputMode = 'reading';
          }
          APP.rerender();
        },
      }, modeSwitchIcon(effectiveMode === 'reading'), span('ws-mode-txt', effectiveMode === 'reading' ? L('终端', 'Term') : L('阅读', 'Read')));
    const wakeBtn = canWake
      ? btn(L('唤醒', 'Wake'), {
        cls: 'sm primary ws-head-wake-btn',
        busyKey: `resume:${s.session_id}`,
        title: L('原地唤醒并恢复原会话上下文', 'Wake and restore this conversation in-place'),
        onclick: () => resumeSessionApi(s.session_id),
      })
      : null;
    const suspBtn = canSusp && !canWake
      ? btn([suspendMoonIcon(14), span('ws-lbl-desk', L('休眠', 'Suspend'))], {
        cls: 'sm ws-head-susp-btn',
        busyKey: `suspend:${s.session_id}`,
        title: L('休眠：结束 Agent 进程释放 CPU/内存，保留终端窗口可原位唤醒', 'Suspend: exit agent process to free CPU/RAM; pane stays resumable'),
        onclick: () => suspendSessionApi(s.session_id),
      })
      : null;
    if (suspBtn) {
      suspBtn.setAttribute('data-action', 'suspend');
      suspBtn.setAttribute('aria-label', L('休眠', 'Suspend'));
    }
    const detailsBtn = h('button', {
      type: 'button',
      class: 'btn sm ws-head-info-btn',
      'aria-label': L('会话详情', 'Session details'),
      title: L('展开右侧检查抽屉（切到终端 / 刷新 / 性能与上下文 / 元数据）', 'Open inspector drawer (terminal / refresh / metrics / metadata)'),
      onclick: () => APP.openDrawer('session', { sessionId: s.session_id }),
    }, span('ws-ico-desk', inspectorPanelIcon(14)), span('ws-lbl-desk', L('详情', 'Details')), span('ws-lbl-mob', L('详情', 'Info')), span('ws-ico-mob', infoDotsIcon()));
    const deskPane = paneBadge ? span('tag host-pfx ws-head-desk-item', paneBadge) : null;
    const deskAgent = agentTag(s.agent);
    deskAgent.classList.add('ws-head-desk-item');
    const deskMux = muxKindOf(s) === 'zellij' ? span('tag mux-zj ws-head-desk-item', 'zellij') : null;
    const deskModel = canSwitchModel
      ? h('button', {
        type: 'button',
        class: 'tag mono ws-model-pill ws-model-btn ws-head-desk-item',
        title: modelDisp.tooltip
          ? `${modelDisp.tooltip}\n\n${L('点击切换模型与思考强度', 'Click to switch model & reasoning effort')}`
          : L('点击切换模型与思考强度', 'Click to switch model & reasoning effort'),
        onclick: () => openModelSwitchModal(s.session_id),
      }, span('ws-model-pill-txt', modelDisp.label || L('选择模型', 'Model')), h('span', { class: 'ws-model-caret', 'aria-hidden': 'true' }, '▾'))
      : (modelDisp.label ? h('span', { class: 'tag mono ws-model-pill ws-head-desk-item', title: modelDisp.tooltip || modelDisp.label }, modelDisp.label) : null);
    const deskStatus = statusInd(s.state, stateText(s.state));
    deskStatus.classList.add('ws-head-desk-item');
    deskStatus.title = stateText(s.state);
    const deskComputePill = isWorkspaceBoundRemote
      ? span('tag soft-compute ws-head-desk-item', headHostChipLabel)
      : null;
    const deskSyncPill = (() => {
      if (S.sync?.available !== true || !primarySync) return null;
      let cls = 'is-synced';
      let dotCls = 'dot-online';
      let label = L('已同步', 'Synced');
      if (primarySync.paused_by_suspend) {
        cls = 'is-paused';
        dotCls = 'dot-suspended';
        label = L('同步暂停', 'Sync paused');
      } else if (primarySync.paused || primarySync.status === 'paused') {
        cls = 'is-paused';
        dotCls = 'dot-degraded';
        label = L('同步暂停', 'Sync paused');
      } else if (primarySync.status === 'conflict' || (primarySync.conflicts_count || 0) > 0) {
        cls = 'is-conflict';
        dotCls = 'dot-error';
        label = primarySync.conflicts_count > 0
          ? L(`冲突 ${primarySync.conflicts_count}`, `Conflict ${primarySync.conflicts_count}`)
          : L('同步冲突', 'Conflict');
      } else if (primarySync.status === 'error' || primarySync.status === 'disconnected') {
        cls = 'is-err';
        dotCls = 'dot-error';
        label = L('同步异常', 'Sync err');
      } else if (['connecting', 'scanning', 'staging'].includes(primarySync.status)) {
        cls = 'is-active';
        dotCls = 'dot-working';
        label = L('同步中', 'Syncing');
      }
      const syncTip = sessionSyncs
        .map((x) => `${x.local_path} <-> ${x.ssh_target}:${x.remote_path}${x.last_error ? ` (${x.last_error})` : ''}`)
        .join('\n');
      return h('button', {
        type: 'button',
        class: `tag sync-pill ws-head-desk-item ${cls}`,
        title: `${syncTip}\n${L('点击管理双向同步', 'Click to manage Mutagen sync')}`,
        onclick: () => APP.openDrawer('session', { sessionId: s.session_id }),
      }, h('i', { class: `dot ${dotCls}` }), span(null, label));
    })();
    W.headEl.replaceChildren(
      h('div', { class: 'ws-head-left', title: titleTip },
        mobMenuBtn,
        mobTitleBtn,
        h('h2', { class: 'ws-head-title', title: headTitleTip }, displayTitle),
        deskPane,
        deskAgent,
        deskMux,
        deskModel,
        deskComputePill,
        deskStatus,
        ...(buildSessionLineagePills(s) || []),
        deskSyncPill),
      h('div', { class: 'ws-head-right' },
        buildFocusConnPill(),
        buildTelemetryStrip(s),
        mobDocsBtn,
        mobOutlineBtn,
        h('div', { class: 'ws-head-tools', role: 'group', 'aria-label': L('会话工具', 'Session tools') },
          buildGitDiffHeaderButton(s),
          buildRewindHeaderButton(s),
          suspBtn,
          buildPortsHeaderControl(s)),
        canRollover
          ? h('button', {
            type: 'button',
            class: 'btn sm ws-rollover-btn ws-head-touch-only',
            'data-action': 'rollover',
            'data-sid': s.session_id,
            'aria-label': L('接力新开', 'Rollover Fresh'),
            title: L('接力新开：提炼上下文并在干净的新会话中继续', 'Rollover Fresh: distill context into a clean new session'),
            onclick: () => APP.openRolloverModal(s.session_id),
          },
          span('ws-rollover-btn-ico', '⇄'),
          span('ws-rollover-btn-label', L('接力新开', 'Rollover Fresh')))
          : null,
        viewToggle,
        mobModeBtn,
        wakeBtn,
        h('div', { class: 'ws-head-focus-grp' },
          buildFocusModeHeaderButton()),
        detailsBtn),
    );
  } else if (W.telSig !== nextTelSig) {
    patchTelemetryStrip(s.session_id);
  }

  const crumbSig = s.is_subagent ? `${s.session_id}|${s.parent_session_id || ''}|${parent ? sessionLabel(parent) : ''}|${lang}` : '';
  if (W.crumbSig !== crumbSig) {
    W.crumbSig = crumbSig;
    if (s.is_subagent) {
      W.crumbEl.classList.remove('ws-hidden');
      W.crumbEl.replaceChildren(
        h('span', { class: 'row' }, span('tag', L('子会话', 'Subagent')), h('span', null, L(`所属 ${parent ? sessionLabel(parent) : s.parent_session_id}`, `Parent: ${parent ? sessionLabel(parent) : s.parent_session_id}`))),
        s.parent_session_id ? btn(L('← 返回主会话', '← Back to parent'), { cls: 'ghost xs', onclick: () => APP.openSession(s.parent_session_id) }) : '',
      );
    } else {
      W.crumbEl.classList.add('ws-hidden');
      W.crumbEl.replaceChildren();
    }
  }

  if (!isShell && !S.transcripts.has(s.session_id)) loadTranscript(s.session_id, { silent: false });
  if (s.pane && !S.previews.has(pvKeyOf(s.pane))) loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: false });
  const effAgentId = sessionAgentId(s);
  const compHostId = hostOf(s);
  if (!isShell) loadSlashCommands(effAgentId, compHostId);
  maybeAutoProbeSessionPorts(s);

  syncOutputViewport(W.vp, s);
  syncOutlineRail(W, s, effectiveMode);
  syncInteractivePromptBar(W, s);

  const C = W.comp;
  C.hostId = compHostId;
  if (s.state === 'suspended') {
    if (C.sid && !C.directRow.classList.contains('ws-hidden')) {
      UI.drafts.set(`ws:msg:${C.sid}`, C.ta.value);
    }
    C.sid = null;
    C.agent = null;
    closeSlashMenu();
    closeFileSuggestMenu();
    UI.mobileComposerToolsOpen = false;
    C.card.dataset.mode = 'direct';
    C.card.classList.remove('has-critical-hint', 'is-mob-tools-open');
    C.mobToolsBar.classList.add('ws-hidden');
    C.readonlyHint.classList.add('ws-hidden');
    C.modeBar.classList.add('ws-hidden');
    C.deliveryAlertEl.classList.add('ws-hidden');
    C.attachBar.classList.add('ws-hidden');
    C.directRow.classList.add('ws-hidden');
    C.pipeSlot.classList.add('ws-hidden');
    C.suspendBanner.classList.remove('ws-hidden');
    const wakeInFlight = UI.busy.has(`resume:${s.session_id}`);
    const hasResume = Boolean(s.resume_id);
    const hasPane = Boolean(s.pane);
    const isRolledOver = Boolean(s.rollover_to);
    const isDesktopTakeover = !s.pane && s.agent === 'dsh' && Boolean(s.discovered_only);
    const suspSig = `${s.session_id}|${s.resume_id || ''}|${s.pane || ''}|${s.rollover_to || ''}|${wakeInFlight ? 1 : 0}|${isDesktopTakeover ? 1 : 0}|${lang}`;
    if (C.suspendBanner.dataset.sig !== suspSig) {
      C.suspendBanner.dataset.sig = suspSig;
      const wakeLabel = isRolledOver && (hasResume || hasPane)
        ? L('在新窗口唤醒原会话', 'Wake in New Window')
        : (hasResume ? L('唤醒原会话', 'Wake Session') : L('唤醒会话', 'Relaunch Session'));
      const showPrimaryWake = !isRolledOver || hasResume || hasPane;
      C.suspendBanner.replaceChildren(
        h('div', { class: 'comp-suspend-info' },
          h('div', { class: 'comp-suspend-title' },
            isDesktopTakeover
              ? L('DeepSeek Harness 桌面会话 · 待接管', 'DeepSeek Harness Desktop · Ready to take over')
              : (isRolledOver
                ? L('会话已接力 · 原记录已保留', 'Session rolled over · history preserved')
                : L('会话已休眠 · 资源已释放', 'Session suspended · resources reclaimed')),
            hasResume
              ? h('code', { class: 'comp-suspend-rid' }, short(s.resume_id, 14))
              : span('tag', L('重开空白会话', 'Fresh on wake'))),
          h('div', { class: 'comp-suspend-sub' },
            isDesktopTakeover
              ? L(
                '已从本地 DeepSeek Harness Desktop 历史只读发现；点击右侧「唤醒原会话」将创建受管 tmux 窗口并接管继续对话（需 Desktop 未占用写入锁）。',
                'Discovered read-only from local DeepSeek Harness Desktop history. Click Wake Session to take over inside a managed tmux window (requires Desktop not holding the write lock).',
              )
              : isRolledOver
                ? L(
                  '该会话已接力至新会话，原记录只读保留；可点右侧在新窗口唤醒原会话，或再次接力新开。',
                  'This session was rolled over into a successor. You can wake the original in a new window or roll over fresh.',
                )
                : hasResume
                  ? L(
                    'Agent 进程已安全退出以节省 CPU/内存，终端窗口与对话记录已保留；点击右侧按钮或在终端按 Enter 即可原地恢复原会话。',
                    'Agent process exited to save CPU/RAM while keeping your pane and transcript intact. Click Wake or press Enter in the terminal to resume in-place.',
                  )
                  : L(
                    'Agent 进程已退出以节省 CPU/内存，终端窗口已保留；点击右侧按钮或在终端按 Enter 将在该目录启动全新交互会话。',
                    'Agent process exited to save CPU/RAM while keeping your pane open. Click Wake or press Enter in the terminal to launch a fresh interactive session.',
                  ))),
        h('div', { class: 'row-nowrap', style: 'gap:8px;flex-shrink:0' },
          isRolledOver
            ? btn(L('⇄ 接力新开', '⇄ Rollover Fresh'), {
              cls: 'sm ghost comp-rollover-btn',
              onclick: () => APP.openRolloverModal(s.session_id),
            })
            : null,
          showPrimaryWake
            ? btn(wakeLabel, {
              cls: 'sm primary comp-wake-btn',
              busyKey: `resume:${s.session_id}`,
              onclick: () => resumeSessionApi(s.session_id),
            })
            : null),
      );
    }
    return;
  }
  C.suspendBanner.classList.add('ws-hidden');
  C.suspendBanner.dataset.sig = '';
  C.modeBar.classList.remove('ws-hidden');

  const readOnlyMsg = s.is_subagent
    ? L('只读子会话 · 无法直接在此发送消息，请返回主会话操作', 'Read-only subagent · Cannot dispatch directly here; return to parent session')
    : (s.state === 'ended'
      ? L('该会话已结束 · 请切换至活跃会话发送指令', 'Session has ended · Switch to an active session to send messages')
      : (!s.pane
        ? L('非 tmux / 桌面后台会话 · 当前仅只读展示，请在原客户端中继续操作', 'Non-tmux / desktop session · Read-only view; continue in the native client')
        : ''));
  if (readOnlyMsg) {
    C.readonlyHint.textContent = readOnlyMsg;
    C.readonlyHint.classList.remove('ws-hidden');
  } else {
    C.readonlyHint.classList.add('ws-hidden');
  }
  const compIsRemote = isRemoteHost(compHostId);
  const compHostRec = compIsRemote ? S.hosts.get(compHostId) : null;
  const sending = UI.busy.has(`send:${s.session_id}`);
  const effCompMode = isShell ? 'direct' : UI.composerMode;
  for (const b of C.modeBtns) {
    b.classList.toggle('ws-hidden', isShell && b.dataset.mode !== 'direct');
    b.classList.toggle('on', b.dataset.mode === effCompMode);
    b.disabled = !!readOnlyMsg;
  }
  const isOfflineDirect = compIsRemote && compHostRec?.status === 'offline' && effCompMode === 'direct';
  const isCriticalHint = Boolean(readOnlyMsg || isOfflineDirect);
  C.card.dataset.mode = effCompMode;
  C.card.classList.toggle('has-critical-hint', isCriticalHint);
  if (sending && effCompMode === 'direct') {
    const compLat = hostLatencyInfo(compHostId, compHostRec);
    const rttPart = compLat.show ? ` · ${fmtRtt(compLat.rttMs)}` : '';
    const proto = compHostRec?.kind === 'peer' ? 'Peer' : 'SSH';
    const hintText = compIsRemote
      ? L(`正在通过 ${proto} 发送至 ${hostDisplayName(compHostId, s)}${rttPart}…`, `Sending over ${proto} to ${hostDisplayName(compHostId, s)}${rttPart}…`)
      : L(`正在发送至 ${hostDisplayName(compHostId, s)}${rttPart}…`, `Sending to terminal${rttPart}…`);
    C.modeHint.classList.add('is-sending-hint', 'is-critical');
    C.card.classList.add('has-critical-hint');
    C.hintState = { isCritical: true, isShell, mode: effCompMode, text: hintText };
  } else {
    C.modeHint.classList.remove('is-sending-hint');
    C.modeHint.classList.toggle('is-critical', isCriticalHint);
    const hintText = readOnlyMsg || (isOfflineDirect
      ? L(`主机 ${hostDisplayName(compHostId, s)} 已离线 · 发送将尝试重连`, `Host ${hostDisplayName(compHostId, s)} is offline · send will attempt reconnect`)
      : (isShell
        ? L('发送终端命令或输入 · Cmd+Enter 执行', 'Send terminal command or input · Cmd+Enter to execute')
        : (effCompMode === 'direct' ? L('输入 / 命令 · @ 引用文件 · Cmd+Enter 发送', '/ commands · @ files · Cmd+Enter to send') : L('可选模板 · 留空使用默认配置', 'Optional routing · Leave blank for defaults'))));
    C.hintState = { isCritical: isCriticalHint, isShell, mode: effCompMode, text: hintText };
  }
  const canSendEsc = Boolean(s.pane && !readOnlyMsg && s.state !== 'suspended');
  const isWorkingNow = s.state === 'working';
  const escBusy = UI.busy.has(`key:${s.session_id}`);
  const showMobTools = Boolean(UI.mobileComposerToolsOpen && effCompMode === 'direct' && !readOnlyMsg);
  C.card.classList.toggle('is-mob-tools-open', showMobTools);
  C.mobMoreBtn.classList.toggle('is-open', showMobTools);
  C.mobMoreBtn.setAttribute('aria-expanded', showMobTools ? 'true' : 'false');
  C.mobMoreBtn.disabled = !!readOnlyMsg;
  C.mobToolsBar.classList.toggle('ws-hidden', !showMobTools);
  C.mobToolEsc.classList.toggle('ws-hidden', !canSendEsc);
  C.mobToolEsc.disabled = escBusy || !canSendEsc;
  C.mobToolSlash.classList.toggle('ws-hidden', isShell);
  C.mobToolFeature.classList.toggle('ws-hidden', isShell);
  C.mobToolDebug.classList.toggle('ws-hidden', isShell);
  if (effCompMode === 'direct' || readOnlyMsg) {
    C.directRow.classList.remove('ws-hidden');
    C.pipeSlot.classList.add('ws-hidden');
    const isMob = window.innerWidth <= 768;
    const wantRows = isMob ? 1 : 2;
    if (C.ta.rows !== wantRows) C.ta.rows = wantRows;
    const ph = readOnlyMsg || (isMob
      ? (isShell
        ? L(`输入命令发送到 ${sessionLabel(s)}…`, `Send command to ${sessionLabel(s)}…`)
        : L(`发消息给 ${sessionLabel(s)}…`, `Message ${sessionLabel(s)}…`))
      : (isShell
        ? L(`输入终端命令发送到 ${sessionLabel(s)}…（Cmd+Enter 执行）`, `Send terminal command to ${sessionLabel(s)}… (Cmd+Enter to execute)`)
        : L(`发消息给 ${sessionLabel(s)}…（输入 / 唤出命令，@ 引用文件，Cmd+Enter 发送）`, `Message ${sessionLabel(s)}… (/ for commands, @ for files, Cmd+Enter to send)`)));
    if (C.ta.placeholder !== ph) C.ta.placeholder = ph;
    if (C.sid !== s.session_id) {
      if (C.sid) UI.drafts.set(`ws:msg:${C.sid}`, C.ta.value);
      UI.composerExpanded = false;
      C.sid = s.session_id;
      C.agent = effAgentId;
      C.hostId = compHostId;
      C.ta.dataset.draft = `ws:msg:${s.session_id}`;
      C.ta.value = draft(`ws:msg:${s.session_id}`);
      C.lastSel = { sid: s.session_id, start: C.ta.value.length, end: C.ta.value.length };
      C.ta.style.height = 'auto';
      autoGrow(C.ta);
      C.syncTaMetrics?.();
      closeSlashMenu();
      closeFileSuggestMenu();
      UI.mobileComposerToolsOpen = false;
      C.card.classList.remove('is-mob-tools-open');
      C.mobMoreBtn.classList.remove('is-open');
      C.mobMoreBtn.setAttribute('aria-expanded', 'false');
      C.mobToolsBar.classList.add('ws-hidden');
    } else {
      C.agent = effAgentId;
      C.hostId = compHostId;
      if (isShell) {
        closeSlashMenu();
        closeFileSuggestMenu();
      }
    }
    const wantSendLabel = sending ? L('发送中…', 'Sending…') : L('发送', 'Send');
    if (C.sendDeskLbl.textContent !== wantSendLabel) {
      C.sendDeskLbl.textContent = wantSendLabel;
      C.sendBtn.setAttribute('aria-label', wantSendLabel);
    }
    const wasDisabled = C.ta.disabled;
    C.ta.disabled = !!readOnlyMsg;
    C.taWrap.classList.toggle('is-disabled', !!readOnlyMsg);
    if (readOnlyMsg) C.syncExpandBtn?.(false, false);
    else if (wasDisabled) {
      autoGrow(C.ta);
      C.syncTaMetrics?.();
    }
    if (!isShell && parseLeadingSlashToken(C.ta.value)) {
      loadSlashCommands(effAgentId, compHostId);
    }
    syncComposerSlashHighlight(C);
    C.slashBtn.classList.toggle('ws-hidden', isShell);
    C.slashBtn.disabled = !!readOnlyMsg;
    C.escBtn.classList.toggle('ws-hidden', !canSendEsc);
    C.escBtn.classList.toggle('is-working', canSendEsc && isWorkingNow);
    C.escBtn.disabled = escBusy || !canSendEsc;
    const wantEscDesk = escBusy ? L('发送中…', 'Sending…') : (isWorkingNow ? L('中断 Esc', 'Stop Esc') : 'Esc');
    const wantEscMob = escBusy ? '…' : 'Esc';
    const wantEscTitle = isWorkingNow
      ? L('向当前终端发送 Esc 中断生成（可用于停止输出或解锁 /rewind）', 'Send Esc to the terminal to interrupt generation')
      : L('向当前终端发送 Esc 键（退出终端菜单或模式）', 'Send Esc key to terminal (exit TUI menu or mode)');
    if (C.escDeskLbl.textContent !== wantEscDesk) C.escDeskLbl.textContent = wantEscDesk;
    if (C.escMobLbl.textContent !== wantEscMob) C.escMobLbl.textContent = wantEscMob;
    C.escBtn.setAttribute('aria-label', wantEscDesk);
    C.escBtn.title = wantEscTitle;
    C.imgBtn.disabled = !!readOnlyMsg;
    C.sendBtn.classList.remove('is-busy');
    C.sendBtn.classList.toggle('is-sending', sending);
    C.sendBtn.disabled = sending || !!readOnlyMsg;
    C.renderDeliveryAlert(s);
    renderAttachBar(s.session_id);
  } else {
    C.directRow.classList.add('ws-hidden');
    C.deliveryAlertEl.classList.add('ws-hidden');
    C.attachBar.classList.add('ws-hidden');
    C.pipeSlot.classList.remove('ws-hidden');
    closeSlashMenu();
    closeFileSuggestMenu();
    renderComposerModeHint(C);
    C.pipeSlot.replaceChildren(workspacePipelineComposer(s, UI.composerMode));
  }
}
