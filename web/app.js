// starfane web console — zero-build ES module entry point
import { HEALTH_POLL_MS, PREVIEW_POLL_MS, TICK_MS, TOKEN_KEY, VIEWS } from './js/constants.js';
import { L, getLang } from './js/i18n.js';
import { $, emptyState, errorBanner, h, skeleton } from './js/dom.js';
import {
  abortInactiveOutputLoads,
  broadcastSessionSeen,
  checkSseLeadership,
  compactAgyDbApi,
  connectSSE,
  isSseLeader,
  isSessionOutputFresh,
  loadAll,
  loadAllTranscript,
  loadEarlierPreview,
  loadEarlierTranscript,
  loadHandoffs,
  loadMemories,
  loadModels,
  loadPrecision,
  loadPreview,
  loadReviews,
  loadSessionOutput,
  loadSlashCommands,
  loadTmuxSessions,
  loadTranscript,
  markSessionSeenApi,
  pollActivePreview,
  pollHealth,
  refreshActiveOnResume,
  refreshReview,
  renameHostApi,
  setOnSessionSeenBroadcast,
  syncStateSilent,
} from './js/api.js';
import { closeSlashMenu, renderAttachBar, updateSlashFromInput } from './js/composer.js';
import { initFileLinkHandler } from './js/file_links.js';
import {
  closeDrawer,
  closeModal,
  openAddMachineModal,
  openBackupModal,
  openCleanupModal,
  openDrawer,
  openEditMachineModal,
  openMigrateSessionModal,
  openRenameHostModal,
  openRewindModal,
  openSettingsModal,
  openSpawnModal,
  renderDrawer,
  renderModal,
} from './js/overlays.js';
import { consumeBootPairParam, openMobilePairModal, stopPairCountdownTimer } from './js/pairing.js';
import { openAgentUpgradeModal } from './js/agent_upgrade.js';
import { openRolloverModal } from './js/rollover.js';
import { syncTerminalZoom } from './js/terminal.js';
import {
  APP,
  S,
  UI,
  alertCount,
  allPipelines,
  compactTranscriptEntry,
  connState,
  createWindowZoomWheelHandler,
  currentSession,
  enc,
  handleWindowZoomKeydown,
  hashStr,
  isFinished,
  muted,
  notifyTopSig,
  onLeaveSession,
  pvKeyOf,
  pvModeOf,
  resolvedTheme,
  rootSessions,
  saveTabFocusMode,
  sessionLabel,
  sessionWindowTitle,
  subagentDisplayName,
  systemTheme,
  windowZoomFactor,
  workspaceHash,
} from './js/store.js';
import { renderDiskAlertBar, renderTop, showWindowZoomToast, syncConnTitle } from './js/topbar.js';
import { viewMemory } from './js/memory.js';
import { viewInbox, viewPipelines, viewReviews } from './js/views.js';
import { collectSessionLinkedDocs } from './js/linked_docs.js';
import {
  ackSessionError,
  collectUserPrompts,
  jumpToPrompt,
  mountOrPatchWorkspace,
  notifyOutputUpdated,
  patchTelemetryStrip,
  scrollToTimelineElement,
  syncScrollLatestBtn,
  updateOutputClock,
} from './js/workspace.js';

let renderTimer = 0;
let renderPassive = false;
let dirtyWhileHidden = false;
let dirtyWhileComposing = false;
let composing = false;
let lastTopSig = '';
let lastNonWsViewSig = '';
let lastDrawerMounted = false;
let lastModalWant = null;

// Active-foreground dwell read-receipt & presence controller (matches backend 90s watch window).
const WEB_ACTIVE_WINDOW_MS = 90_000;
const WEB_SEEN_DWELL_MS = 1_500;
const WEB_TURN_AUTO_SEEN_GRACE_MS = 15_000;
const WEB_PRESENCE_THROTTLE_MS = 30_000;
const WEB_MOUSEMOVE_THROTTLE_MS = 2_000;
const WEB_SEEN_CACHE_MAX = 256;

let lastUserActivityMs = document.visibilityState === 'visible' ? Date.now() : 0;
let lastMouseMoveActivityMs = 0;
let webSeenSyncTimer = 0;
let seenDwellTimer = 0;
let seenDwellTarget = null;
let lastPresence = { sid: '', ts: 0 };
const reportedSeenMap = new Map();

function isWindowFocused() {
  return typeof document.hasFocus !== 'function' || document.hasFocus();
}

function isUserActivelyPresent(now = Date.now()) {
  return document.visibilityState === 'visible'
    && isWindowFocused()
    && lastUserActivityMs > 0
    && (now - lastUserActivityMs) <= WEB_ACTIVE_WINDOW_MS;
}

function hasFreshActivityForTurn(stateMs) {
  return lastUserActivityMs > 0 && lastUserActivityMs >= (stateMs - WEB_TURN_AUTO_SEEN_GRACE_MS);
}

function clearWebSeenDwell() {
  if (seenDwellTimer) {
    clearTimeout(seenDwellTimer);
    seenDwellTimer = 0;
  }
  seenDwellTarget = null;
}

function setReportedSeen(sid, stateMs) {
  if (!sid || !(stateMs > 0)) return;
  const prev = reportedSeenMap.get(sid) || 0;
  if (stateMs <= prev) return;
  reportedSeenMap.delete(sid);
  reportedSeenMap.set(sid, stateMs);
  if (reportedSeenMap.size > WEB_SEEN_CACHE_MAX) {
    for (const k of reportedSeenMap.keys()) {
      if (!S.sessions.has(k)) reportedSeenMap.delete(k);
    }
    while (reportedSeenMap.size > WEB_SEEN_CACHE_MAX) {
      const oldest = reportedSeenMap.keys().next().value;
      if (oldest === undefined) break;
      reportedSeenMap.delete(oldest);
    }
  }
}

function maybeSendPresence(sid, now = Date.now()) {
  if (!sid) return;
  if (lastPresence.sid !== sid || (now - lastPresence.ts) >= WEB_PRESENCE_THROTTLE_MS) {
    lastPresence = { sid, ts: now };
    markSessionSeenApi(sid, { watching: true });
  }
}

function syncWebSeen() {
  if (!S.loaded || S.authNeeded || UI.view !== 'workspace') {
    clearWebSeenDwell();
    return;
  }
  const cur = currentSession();
  if (!cur || !cur.session_id || cur.is_subagent || cur.state === 'ended' || cur.state === 'suspended') {
    clearWebSeenDwell();
    return;
  }
  const now = Date.now();
  if (!isUserActivelyPresent(now)) {
    clearWebSeenDwell();
    return;
  }

  const sid = cur.session_id;
  if (cur.state === 'idle' || cur.state === 'error') {
    const stateMs = Number(cur.state_since_ms || cur.last_event_ms || 0);
    if (stateMs > 0 && (reportedSeenMap.get(sid) || 0) < stateMs && hasFreshActivityForTurn(stateMs)) {
      if (seenDwellTimer && seenDwellTarget?.sid === sid && seenDwellTarget?.stateMs === stateMs) {
        return;
      }
      clearWebSeenDwell();
      seenDwellTarget = { sid, stateMs };
      seenDwellTimer = setTimeout(() => {
        seenDwellTimer = 0;
        seenDwellTarget = null;
        if (!S.loaded || S.authNeeded || UI.view !== 'workspace') return;
        const latest = currentSession();
        if (!latest || latest.is_subagent || latest.session_id !== sid) return;
        if (latest.state !== 'idle' && latest.state !== 'error') return;
        const latestMs = Number(latest.state_since_ms || latest.last_event_ms || 0);
        const fireNow = Date.now();
        if (latestMs !== stateMs || !isUserActivelyPresent(fireNow) || !hasFreshActivityForTurn(stateMs)) return;
        if ((reportedSeenMap.get(sid) || 0) >= stateMs) return;
        setReportedSeen(sid, stateMs);
        lastPresence = { sid, ts: fireNow };
        markSessionSeenApi(sid, { seenStateSinceMs: stateMs, watching: true });
        broadcastSessionSeen(sid, stateMs);
      }, WEB_SEEN_DWELL_MS);
      return;
    }
    clearWebSeenDwell();
    if (stateMs <= 0 || (reportedSeenMap.get(sid) || 0) >= stateMs) {
      maybeSendPresence(sid, now);
    }
    return;
  }

  clearWebSeenDwell();
  if (
    cur.state === 'working'
    || cur.state === 'starting'
    || cur.state === 'needs_permission'
    || cur.state === 'needs_input'
  ) {
    maybeSendPresence(sid, now);
  }
}

function scheduleWebSeenSync() {
  if (webSeenSyncTimer) return;
  webSeenSyncTimer = setTimeout(() => {
    webSeenSyncTimer = 0;
    syncWebSeen();
  }, 0);
}

function markUserActivity() {
  lastUserActivityMs = Date.now();
  scheduleWebSeenSync();
}

function markMouseActivity() {
  const now = Date.now();
  if ((now - lastMouseMoveActivityMs) < WEB_MOUSEMOVE_THROTTLE_MS) return;
  lastMouseMoveActivityMs = now;
  lastUserActivityMs = now;
  scheduleWebSeenSync();
}

function schedule() {
  if (document.hidden) { dirtyWhileHidden = true; return; }
  if (renderTimer && !renderPassive) return;
  if (renderTimer) { clearTimeout(renderTimer); renderTimer = 0; }
  renderPassive = false;
  renderTimer = setTimeout(() => { renderTimer = 0; rerender(); }, 32);
}

function schedulePassive() {
  if (document.hidden) { dirtyWhileHidden = true; return; }
  if (renderTimer) return;
  renderPassive = true;
  renderTimer = setTimeout(() => { renderTimer = 0; renderPassive = false; rerender(); }, 120);
}

function compactTranscript(sessionId) {
  if (!sessionId) return;
  if (compactTranscriptEntry(sessionId)) {
    notifyOutputUpdated(sessionId);
    schedule();
  }
}

function computeTopSig(alerts) {
  const cs = connState();
  const liveSessions = rootSessions().filter((s) => !s.is_subagent && s.state !== 'ended' && !!s.pane).length;
  const activePipes = allPipelines().filter((p) => !isFinished(p)).length;
  const pendingVerdicts = [...S.reviews.values()].reduce(
    (n, r) => n + (r.findings || []).filter((f) => f.falsifier?.verdict === 'needs_human' && !f.feedback).length,
    0,
  );
  const upMin = S.uptimeMs != null ? Math.floor(S.uptimeMs / 60000) : -1;
  const quotaTopSig = `${UI.quotaDisplayMode || 'auto'}:${S.quotaHost || 'local'}:${[...S.quotaByHost.entries()].map(([hid, sn]) => `${hid}@${sn?.updated_ms || 0}`).sort().join(',')}`;
  const todayTok = S.todayUsage?.total_tokens ?? '';
  const todayIn = S.todayUsage?.input_tokens ?? '';
  const todayOut = S.todayUsage?.output_tokens ?? '';
  return `${getLang()}|${resolvedTheme()}|${UI.themePref}|${UI.themeMenu ? 1 : 0}|${systemTheme()}|${UI.view}|${cs}|${S.conn}|${S.restarting ? 1 : 0}|${S.uiUpdateAvailable ? 1 : 0}|${S.version}|${todayTok}|${todayIn}|${todayOut}|${upMin}|${liveSessions}|${alerts}|${activePipes}|${pendingVerdicts}|${quotaTopSig}|${S.quotaLoading.size}|${notifyTopSig()}|${S.windowZoom}|${S.interceptZoomKeys ? 1 : 0}`;
}

function computeNonWsViewSig() {
  const busySig = [...UI.busy].sort().join(',');
  const head = `${UI.view}|${getLang()}|${resolvedTheme()}|${S.authNeeded ? 1 : 0}|${S.loaded ? 1 : 0}|${S.loadError || ''}|${UI.arg || ''}|${busySig}|${S.artifacts.size}|${S.activity?.length || 0}`;
  if (!S.loaded) return head;
  if (UI.view === 'pipelines') {
    const pSig = allPipelines().map((p) => {
      const stages = Array.isArray(p.stages)
        ? p.stages.map((st) => `${st?.id || ''}:${st?.status || ''}:${st?.session_id || ''}:${(st?.artifacts || []).length}`).join(',')
        : '';
      return `${p.id}:${p.status}:${p.current_stage || ''}:${p.updated_ms || 0}:${UI.selStage?.[p.id] || ''}:${stages}`;
    }).join('|');
    return hashStr(`${head}|${UI.pipeFilter}|${pSig}|${[...UI.open].sort().join(',')}`);
  }
  if (UI.view === 'reviews') {
    const rSig = [...S.reviews.values()].map((r) => `${r.id}:${r.status || ''}:${(r.findings || []).map((f) => `${f.finding?.id}:${f.falsifier?.verdict || ''}:${f.feedback ? 1 : 0}`).join(';')}`).join('|');
    return hashStr(`${head}|${UI.revTab}|${UI.precAgent}|${S.reviewsState}|${S.reviewsErr || ''}|${S.precisionState}|${S.precisionErr || ''}|${S.precision?.length || 0}|${rSig}|${[...UI.open].sort().join(',')}`);
  }
  if (UI.view === 'memory') {
    const mSig = S.memories.map((hit) => {
      const m = hit?.memory || hit;
      return `${m?.id || ''}:${m?.updated_ms || 0}:${m?.pinned ? 1 : 0}:${m?.archived ? 1 : 0}:${m?.source_host || ''}`;
    }).join('|');
    const pol = S.skillsInventory?.policy;
    const polSig = pol
      ? `${pol.mode || 'manual'}:${pol.interval_secs || 300}:${pol.last_auto_sync_ms || 0}:${(pol.rules || []).map((r) => `${r.skill_name}:${r.enabled ? 1 : 0}`).join(',')}`
      : '';
    const skSig = `${UI.memTab || 'memories'}|${S.skillsState || 'idle'}|${S.skillsErr || ''}|${S.skillsInventory?.generated_ms || 0}|${S.skillsInventory?.skills?.length || 0}|${UI.skillsQuery || ''}|${UI.skillsFilter || 'all'}|${polSig}`;
    return hashStr(`${head}|${skSig}|${S.memoriesState}|${S.memoriesErr || ''}|${S.memoriesStats?.total || 0}|${UI.memQuery}|${UI.memScope}|${UI.memHost || ''}|${UI.memProject}|${UI.memSource}|${UI.memTag}|${UI.memShowArchived ? 1 : 0}|${UI.memConfirmDeleteId || ''}|${[...UI.memExpanded].sort().join(',')}|${mSig}`);
  }
  const sessSig = rootSessions().map((s) => {
    const tr = S.transcripts.get(s.session_id);
    const lt = S.liveTails.get(s.session_id);
    const pv = s.pane ? S.previews.get(pvKeyOf(s.pane)) : null;
    const wi = UI.promptWriteIn.get(s.session_id);
    return `${s.session_id}:${s.state}:${s.last_event_ms || 0}:${s.last_error || ''}:${s.pane || ''}:${tr?.liveTailUpdatedMs || tr?.updatedMs || 0}:${lt?.hash || ''}:${pv?.hash || ''}:${wi?.open ? 1 : 0}`;
  }).join('|');
  const pipeMin = allPipelines().map((p) => `${p.id}:${p.status}:${p.current_stage || ''}:${p.updated_ms || 0}`).join('|');
  const revMin = [...S.reviews.values()].map((r) => `${r.id}:${(r.findings || []).filter((f) => f.falsifier?.verdict === 'needs_human' && !f.feedback).length}`).join('|');
  const attnSig = (S.attention || []).map((a) => `${a.kind}:${a.session_id || ''}:${a.pipeline_id || ''}:${a.review_id || ''}:${a.since_ms || 0}:${a.title || ''}`).join(';');
  return hashStr(`${head}|${alertCount()}|${attnSig}|${sessSig}|${pipeMin}|${revMin}|${[...UI.open].sort().join(',')}`);
}

function setFocusMode(on) {
  const want = Boolean(on);
  if (want && UI.view !== 'workspace') {
    UI.focusMode = true;
    saveTabFocusMode(true);
    go('workspace', currentSession()?.session_id || UI.selSession || '');
    return;
  }
  if (UI.focusMode === want) return;
  UI.focusMode = want;
  saveTabFocusMode(want);
  if (want) {
    UI.mobileSessionsOpen = false;
    UI.themeMenu = false;
    UI.muteMenu = false;
  }
  if (UI.view === 'workspace') {
    const sid = currentSession()?.session_id || UI.arg || UI.selSession || '';
    history.replaceState(null, '', workspaceHash(sid, want));
  }
  rerender();
}

function toggleFocusMode() {
  setFocusMode(!UI.focusMode);
}

function renderView() {
  const el = $('#view');
  const appEl = $('#app');
  const isWs = UI.view === 'workspace' && S.loaded;
  const wantFull = UI.view === 'workspace';
  const activeFocus = Boolean(UI.focusMode && UI.view === 'workspace' && (!S.loaded || currentSession()));
  const wantCls = `view${wantFull ? ' full-h' : ''}`;
  if (el.className !== wantCls) el.className = wantCls;
  if (appEl) {
    appEl.classList.toggle('is-ws-view', wantFull);
    appEl.classList.toggle('is-focus-mode', activeFocus);
  }
  document.documentElement.classList.toggle('is-focus-mode', activeFocus);
  if (isWs) {
    lastNonWsViewSig = '';
    mountOrPatchWorkspace(el);
    return;
  }
  const viewSig = computeNonWsViewSig();
  if (viewSig === lastNonWsViewSig && el.firstChild) return;
  lastNonWsViewSig = viewSig;
  let content;
  if (S.authNeeded && !S.loaded) {
    content = emptyState(
      L('需要认证登录', 'Authentication Required'),
      L('请在弹窗中输入电脑端 6 位配对码，或粘贴本地访问令牌登录。', 'Enter the 6-digit pairing code from desktop or paste your access token in the dialog.'),
    );
  } else if (!S.loaded) {
    content = S.loadError
      ? errorBanner(L(`无法连接 starfane daemon：${S.loadError}`, `Cannot connect to starfane daemon: ${S.loadError}`), L('重新连接', 'Reconnect'), loadAll)
      : h('div', { class: 'card' }, skeleton(6));
  } else {
    const fn = { inbox: viewInbox, pipelines: viewPipelines, reviews: viewReviews, memory: viewMemory }[UI.view] || viewInbox;
    content = fn();
  }
  const nodes = [S.loaded && S.loadError ? errorBanner(L(`状态同步异常：${S.loadError}`, `State sync error: ${S.loadError}`), L('重试同步', 'Retry sync'), loadAll) : null, content].filter(Boolean);
  el.replaceChildren(...nodes);
}

function computeDocumentTitle(alerts) {
  let baseTitle = L('starfane · 控制面', 'starfane · Control Plane');
  if (UI.view === 'workspace') {
    const cur = currentSession();
    if (cur) {
      const winName = sessionWindowTitle(cur) || cur.tmux_target || cur.pane || L('控制面', 'Control Plane');
      if (UI.focusMode) {
        const needsAttn = cur.state === 'needs_permission' || cur.state === 'needs_input' || cur.state === 'error';
        return `${needsAttn ? '! ' : ''}${winName}`;
      }
      baseTitle = winName;
    }
  } else if (UI.view === 'inbox') {
    baseTitle = `starfane · ${L('待处理', 'Inbox')}`;
  } else if (UI.view === 'pipelines') {
    baseTitle = `starfane · ${L('流水线', 'Pipelines')}`;
  } else if (UI.view === 'reviews') {
    baseTitle = `starfane · ${L('代码评审', 'Reviews')}`;
  } else if (UI.view === 'memory') {
    baseTitle = `starfane · ${L('记忆', 'Memory')}`;
  }
  return `${alerts ? `(${alerts}) ` : ''}${baseTitle}`;
}

let topDirtyWhileFocus = false;

function rerender() {
  if (composing) { dirtyWhileComposing = true; return; }
  dirtyWhileHidden = false;
  dirtyWhileComposing = false;
  const a = document.activeElement;
  const fk = a && a.dataset ? a.dataset.draft : null;
  const sel = fk && a.selectionStart != null ? [a.selectionStart, a.selectionEnd] : null;
  const taScroll = fk ? [a.scrollTop, a.scrollLeft] : null;
  const viewEl = $('#view');
  const persistentWsMounted = UI.view === 'workspace' && S.loaded && UI.wsShell?.grid?.parentNode === viewEl;
  const termBox = persistentWsMounted ? null : $('.term-viewport');
  const termScroll = termBox ? {
    sid: termBox.dataset.sid,
    mode: termBox.dataset.mode,
    top: termBox.scrollTop,
    atBottom: termBox.scrollHeight - termBox.scrollTop - termBox.clientHeight < 36,
  } : null;
  const drawerBody = UI.drawer ? $('.drawer-body') : null;
  const drawerTop = drawerBody ? drawerBody.scrollTop : 0;
  const modalEl = $('#modal');
  const modalScrollEl = modalEl?.open ? (modalEl.querySelector('.modal-body') || modalEl) : null;
  const modalTop = modalScrollEl ? modalScrollEl.scrollTop : 0;

  const activeFocus = Boolean(UI.focusMode && UI.view === 'workspace' && (!S.loaded || currentSession()));
  const alerts = alertCount();
  if (activeFocus) {
    topDirtyWhileFocus = true;
  } else {
    const topSig = computeTopSig(alerts);
    if (topSig !== lastTopSig || topDirtyWhileFocus || !UI.topShell) {
      topDirtyWhileFocus = false;
      lastTopSig = topSig;
      renderTop();
    } else {
      topDirtyWhileFocus = false;
      syncConnTitle();
    }
  }
  renderDiskAlertBar();
  renderView();
  if (UI.drawer || lastDrawerMounted) {
    renderDrawer();
    lastDrawerMounted = Boolean(UI.drawer);
  }
  const wantModal = S.authNeeded ? 'auth' : UI.modal;
  if (wantModal || lastModalWant) {
    renderModal();
    lastModalWant = wantModal;
  }

  if (UI.drawer && drawerTop) {
    const nextDrawer = $('.drawer-body');
    if (nextDrawer) nextDrawer.scrollTop = drawerTop;
  }
  if (modalEl?.open && modalTop) {
    const nextModalScroll = modalEl.querySelector('.modal-body') || modalEl;
    if (nextModalScroll !== modalScrollEl) nextModalScroll.scrollTop = modalTop;
  }
  const nextTitle = computeDocumentTitle(alerts);
  if (document.title !== nextTitle) document.title = nextTitle;
  if (!persistentWsMounted) {
    const nextTerm = $('.term-viewport');
    if (nextTerm && nextTerm !== termBox) {
      const samePane = termScroll && termScroll.sid === nextTerm.dataset.sid && termScroll.mode === nextTerm.dataset.mode;
      nextTerm.scrollTop = (!samePane || termScroll.atBottom) ? nextTerm.scrollHeight : termScroll.top;
      syncScrollLatestBtn(nextTerm);
    }
  }
  if (fk) {
    const n = document.querySelector(`[data-draft="${CSS.escape(fk)}"]`);
    if (n && n !== document.activeElement) {
      n.focus({ preventScroll: true });
      if (sel) { try { n.setSelectionRange(sel[0], sel[1]); } catch { /* ignore */ } }
    }
    if (n && taScroll && (n !== a || n.scrollTop !== taScroll[0] || n.scrollLeft !== taScroll[1])) {
      n.scrollTop = taScroll[0];
      n.scrollLeft = taScroll[1];
    }
  }
  syncWebSeen();
}

function go(view, arg) {
  if (view !== 'workspace' && UI.focusMode) {
    UI.focusMode = false;
    saveTabFocusMode(false);
  }
  if (view === 'workspace') {
    location.hash = workspaceHash(arg || '', UI.focusMode);
    return;
  }
  location.hash = `#/${view}${arg ? `/${enc(arg)}` : ''}`;
}

function openSession(id) {
  lastUserActivityMs = Date.now();
  const prevSid = UI.selSession;
  onLeaveSession(prevSid, id);
  UI.selSession = id;
  UI.arg = id;
  UI.mobileSessionsOpen = false;
  UI.mobileComposerToolsOpen = false;
  const s = S.sessions.get(id);
  abortInactiveOutputLoads(id, s?.pane || null);
  if (s) loadSessionOutput(s, { silent: false });
  const wantHash = workspaceHash(id, UI.focusMode);
  if (UI.view === 'workspace') {
    if (location.hash !== wantHash) history.pushState(null, '', wantHash);
    rerender();
    syncWebSeen();
  } else {
    go('workspace', id);
    syncWebSeen();
  }
}

function route() {
  const prevSid = UI.selSession;
  UI.mobileSessionsOpen = false;
  UI.mobileComposerToolsOpen = false;
  const rawFull = location.hash.replace(/^#\/?/, '') || 'workspace';
  const qIdx = rawFull.indexOf('?');
  const raw = qIdx === -1 ? rawFull : rawFull.slice(0, qIdx);
  const hashParams = qIdx === -1 ? null : new URLSearchParams(rawFull.slice(qIdx + 1));
  const slash = raw.indexOf('/');
  let v = slash === -1 ? raw : raw.slice(0, slash);
  const a = slash === -1 ? '' : raw.slice(slash + 1);
  if (v === 'sessions') v = 'workspace';
  if (v === 'debug') { v = 'pipelines'; UI.pipeFilter = 'debug'; }
  UI.view = VIEWS.includes(v) ? v : 'workspace';
  if (a) {
    try { UI.arg = decodeURIComponent(a); } catch { UI.arg = a; }
  } else {
    UI.arg = null;
  }
  if (UI.view !== 'workspace') {
    if (UI.focusMode) {
      UI.focusMode = false;
      saveTabFocusMode(false);
    }
  } else {
    if (hashParams?.has('mode')) {
      const m = hashParams.get('mode');
      if (m === 'raw' || m === 'reading') UI.outputMode = m;
    }
    if (hashParams?.has('focus')) {
      const want = hashParams.get('focus') === '1' || hashParams.get('focus') === 'true';
      UI.focusMode = want;
      saveTabFocusMode(want);
    } else if (UI.focusMode && UI.arg) {
      history.replaceState(null, '', workspaceHash(UI.arg, true));
    }
  }
  if (UI.view === 'workspace' && UI.arg && S.sessions.has(UI.arg)) {
    if (prevSid !== UI.arg) onLeaveSession(prevSid, UI.arg);
    UI.selSession = UI.arg;
  }
  if (UI.view === 'reviews') {
    if (S.reviewsState === 'idle' || S.reviewsState === 'err') loadReviews();
    if (S.precisionState === 'idle') loadPrecision();
  }
  if (UI.view === 'memory' && S.memoriesState === 'idle') {
    loadMemories();
  }
  const s = currentSession();
  if (UI.view === 'workspace' && s) {
    if (s.agent !== 'shell' && !S.transcripts.has(s.session_id)) loadTranscript(s.session_id, { silent: false });
    if (s.pane && !S.previews.has(pvKeyOf(s.pane))) loadPreview(s.pane, { mode: pvModeOf(s.pane), silent: false });
  }
  schedule();
}

// Wire cross-module callback registry before boot.
Object.assign(APP, {
  schedule,
  schedulePassive,
  rerender,
  go,
  openSession,
  setFocusMode,
  toggleFocusMode,
  openDrawer,
  closeDrawer,
  openSpawnModal,
  openSettingsModal,
  onWindowZoomChanged: (z) => {
    syncTerminalZoom(z);
    UI.wsShell?.syncSidebarWidth?.();
    syncMobileViewport();
  },
  openAddMachineModal,
  openEditMachineModal,
  openRenameHostModal,
  openBackupModal,
  openCleanupModal,
  openMigrateSessionModal,
  openRewindModal,
  openRolloverModal: (sid) => openRolloverModal(sid),
  openMobilePairModal,
  openAgentUpgradeModal,
  closeModal,
  notifyOutputUpdated,
  updateOutputClock,
  patchTelemetryStrip,
  compactTranscript,
  collectUserPrompts,
  collectSessionLinkedDocs,
  jumpToPrompt,
  scrollToTimelineElement,
  loadAll,
  syncStateSilent,
  loadSessionOutput,
  loadTranscript,
  loadEarlierTranscript,
  loadAllTranscript,
  loadPreview,
  loadEarlierPreview,
  loadModels,
  loadMemories,
  loadTmuxSessions,
  loadSlashCommands,
  loadHandoffs,
  loadReviews,
  refreshReview,
  loadPrecision,
  connectSSE,
  renameHost: renameHostApi,
  updateSlashFromInput,
  renderAttachBar,
  closeSlashMenu,
  ackSessionError,
  compactAgyDb: compactAgyDbApi,
  ensureOverlayFieldVisible: ensureFocusedOverlayFieldVisible,
});

// Global listeners.
document.addEventListener('compositionstart', () => { composing = true; });
document.addEventListener('compositionend', () => {
  composing = false;
  if (dirtyWhileComposing) {
    dirtyWhileComposing = false;
    schedule();
  }
});
document.addEventListener('toggle', (e) => {
  const d = e.target;
  if (d instanceof HTMLDetailsElement && d.dataset.k) {
    if (d.open) {
      UI.open.add(d.dataset.k);
      if (d.classList.contains('live-tail')) {
        const cur = currentSession();
        if (cur?.pane) loadPreview(cur.pane, { mode: pvModeOf(cur.pane), silent: true });
      }
    } else UI.open.delete(d.dataset.k);
  }
}, true);
const clickedInside = (e, sel) => (
  typeof e.composedPath === 'function'
  && e.composedPath().some((n) => n instanceof Element && n.matches?.(sel))
) || Boolean(e.target?.closest?.(sel));
document.addEventListener('click', (e) => {
  if (UI.themeMenu && !clickedInside(e, '.theme-wrap')) { UI.themeMenu = false; schedule(); }
  if (UI.muteMenu && !clickedInside(e, '.mute-wrap')) { UI.muteMenu = false; schedule(); }
  if (UI.slash.open && !clickedInside(e, '.composer-card')) closeSlashMenu();
  if (UI.mobileComposerToolsOpen && !clickedInside(e, '.composer-card')) { UI.mobileComposerToolsOpen = false; schedule(); }
});
window.addEventListener('hashchange', route);
window.addEventListener('popstate', route);
window.addEventListener('keydown', (e) => {
  handleWindowZoomKeydown(e, {
    onZoomChange: (nextZoom) => {
      showWindowZoomToast(nextZoom);
      rerender();
    },
  });
}, { capture: true });
window.addEventListener('wheel', createWindowZoomWheelHandler({
  threshold: 40,
  onZoomChange: (nextZoom) => {
    showWindowZoomToast(nextZoom);
    rerender();
  },
}), { passive: false, capture: true });
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && UI.themeMenu) { UI.themeMenu = false; schedule(); return; }
  if (e.key === 'Escape' && UI.muteMenu) { UI.muteMenu = false; schedule(); return; }
  if (e.key === 'Escape' && UI.mobileComposerToolsOpen) { UI.mobileComposerToolsOpen = false; schedule(); return; }
  if (e.key === 'Escape' && UI.drawer) { closeDrawer(); return; }
  if (e.key === 'Escape' && UI.mobileSessionsOpen) { UI.mobileSessionsOpen = false; schedule(); return; }
  if (e.metaKey || e.ctrlKey || e.altKey) return;
  const t = e.target;
  if (t && (/^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName) || t.isContentEditable)) return;
  if (UI.modal || S.authNeeded || document.querySelector('dialog[open]')) return;
  if (!UI.drawer && UI.view === 'workspace' && (e.key === 'f' || e.key === 'F') && currentSession()) {
    toggleFocusMode();
    e.preventDefault();
    return;
  }
  if (UI.focusMode) return;
  const n = Number(e.key);
  if (n >= 1 && n <= VIEWS.length) go(VIEWS[n - 1]);
  else if (e.key === 'n') { openSpawnModal(); e.preventDefault(); }
});
const modalEl = $('#modal');
modalEl.addEventListener('close', () => { stopPairCountdownTimer(); if (!S.authNeeded) UI.modal = null; });
modalEl.addEventListener('cancel', (e) => { if (S.authNeeded) e.preventDefault(); });
modalEl.addEventListener('click', (e) => { if (e.target.id === 'modal' && !S.authNeeded) closeModal(); });

function ensureFocusedOverlayFieldVisible(el) {
  if (!el || !el.isConnected) return;
  if (!/^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName)) return;
  const body = el.closest('.modal-body, .drawer-body');
  if (!body) return;
  if (typeof el._autoGrow === 'function') {
    el._autoGrow();
  }
  const bodyRect = body.getBoundingClientRect();
  const elRect = el.getBoundingClientRect();
  if (bodyRect.height <= 0) return;
  const z = windowZoomFactor();
  const pad = 12 * z;
  if (elRect.bottom > bodyRect.bottom - pad) {
    const delta = (elRect.bottom - (bodyRect.bottom - pad)) / z;
    body.scrollTop = Math.min(Math.max(0, body.scrollHeight - body.clientHeight), Math.max(0, body.scrollTop + delta));
  } else if (elRect.top < bodyRect.top + pad) {
    const delta = ((bodyRect.top + pad) - elRect.top) / z;
    body.scrollTop = Math.max(0, body.scrollTop - delta);
  }
}

for (const host of [modalEl, $('#drawer-root')].filter(Boolean)) {
  host.addEventListener('focusin', (e) => {
    const t = e.target;
    if (!t || window.innerWidth > 960 || !/^(INPUT|TEXTAREA)$/.test(t.tagName)) return;
    requestAnimationFrame(() => ensureFocusedOverlayFieldVisible(t));
    setTimeout(() => {
      if (document.activeElement === t) ensureFocusedOverlayFieldVisible(t);
    }, 280);
  });
}

let vvRaf = 0;
let maxNarrowInnerH = window.innerHeight;
let lastNarrowW = window.innerWidth;
let lastVvHeight = 0;
let lastKbInset = 0;

function syncMobileViewport() {
  const narrow = window.innerWidth <= 960;
  const vv = window.visualViewport;
  if (!narrow || !vv) {
    document.documentElement.style.removeProperty('--app-h');
    document.documentElement.style.removeProperty('--kb-inset');
    document.documentElement.classList.remove('kb-open');
    lastVvHeight = 0;
    lastKbInset = 0;
    return;
  }
  if (Math.abs(window.innerWidth - lastNarrowW) > 40) {
    maxNarrowInnerH = window.innerHeight;
  } else {
    maxNarrowInnerH = Math.max(maxNarrowInnerH, window.innerHeight);
  }
  lastNarrowW = window.innerWidth;
  const hPx = Math.max(220, Math.round(vv.height));
  const kbInset = Math.max(0, Math.round(window.innerHeight - vv.height - vv.offsetTop));
  document.documentElement.style.setProperty('--app-h', `calc(${hPx}px / var(--sf-ui-zoom, 1))`);
  document.documentElement.style.setProperty('--kb-inset', `calc(${kbInset}px / var(--sf-ui-zoom, 1))`);
  const kbOpen = kbInset > 100 || (maxNarrowInnerH - vv.height > 120);
  const wasKbOpen = document.documentElement.classList.contains('kb-open');
  const dimsChanged = hPx !== lastVvHeight || kbInset !== lastKbInset;
  lastVvHeight = hPx;
  lastKbInset = kbInset;
  document.documentElement.classList.toggle('kb-open', kbOpen);
  if (kbOpen && (!wasKbOpen || dimsChanged)) {
    const actEl = document.activeElement;
    if (actEl && (modalEl?.open && modalEl.contains(actEl) || $('#drawer-root')?.contains(actEl))) {
      requestAnimationFrame(() => ensureFocusedOverlayFieldVisible(actEl));
    }
    const vp = UI.wsShell?.vp || $('.term-viewport');
    if (vp && vp.scrollHeight - vp.scrollTop - vp.clientHeight < 96) {
      requestAnimationFrame(() => {
        if (vp.isConnected) vp.scrollTop = vp.scrollHeight;
      });
    }
  }
}

function scheduleViewportSync() {
  if (vvRaf) return;
  vvRaf = requestAnimationFrame(() => {
    vvRaf = 0;
    syncMobileViewport();
  });
}

async function boot() {
  syncTerminalZoom(S.windowZoom);
  syncMobileViewport();
  window.addEventListener('resize', scheduleViewportSync, { passive: true });
  if (window.visualViewport) {
    window.visualViewport.addEventListener('resize', scheduleViewportSync, { passive: true });
    window.visualViewport.addEventListener('scroll', scheduleViewportSync, { passive: true });
  }
  const u = new URL(location.href);
  const tk = u.searchParams.get('token');
  const hadZoom = u.searchParams.has('zoom');
  if (tk) {
    localStorage.setItem(TOKEN_KEY, tk);
  }
  if (tk || hadZoom) {
    u.searchParams.delete('token');
    u.searchParams.delete('zoom');
    history.replaceState(null, '', u.pathname + u.search + u.hash);
  }
  await consumeBootPairParam();
  route();
  initFileLinkHandler();
  rerender();
  const healthP = pollHealth();
  await loadAll();
  connectSSE();
  await healthP;
  loadModels();
  setInterval(() => {
    if (document.hidden && !isSseLeader()) return;
    pollHealth();
  }, HEALTH_POLL_MS);
  setInterval(pollActivePreview, PREVIEW_POLL_MS);
  let lastLeaderSafetySyncAt = Date.now();
  setInterval(() => {
    if (document.hidden) return;
    const now = Date.now();
    const sseHealthy = connState() === 'live' && (now - (S.lastSseAt || 0)) < 45_000;
    if (!sseHealthy || (isSseLeader() && (now - lastLeaderSafetySyncAt) >= 120_000)) {
      lastLeaderSafetySyncAt = now;
      syncStateSilent();
    }
    if (UI.view === 'workspace' && !UI.drawer && !muted() && computeTopSig(alertCount()) === lastTopSig) return;
    const sel = window.getSelection?.();
    if (sel && !sel.isCollapsed && $('.term-viewport')?.contains(sel.anchorNode)) return;
    schedulePassive();
  }, TICK_MS);
  setOnSessionSeenBroadcast((sid, ms) => {
    if (!sid) return;
    const stateMs = Number(ms) || 0;
    if (stateMs <= 0) return;
    setReportedSeen(sid, stateMs);
    if (seenDwellTimer && seenDwellTarget?.sid === sid && seenDwellTarget?.stateMs <= stateMs) {
      clearWebSeenDwell();
    }
  });
  for (const evName of ['pointerdown', 'keydown', 'touchstart']) {
    window.addEventListener(evName, markUserActivity, { passive: true, capture: true });
  }
  window.addEventListener('mousemove', markMouseActivity, { passive: true, capture: true });
  window.addEventListener('wheel', markMouseActivity, { passive: true, capture: true });

  let lastFocusRefreshAt = Date.now();
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      clearWebSeenDwell();
      if (webSeenSyncTimer) {
        clearTimeout(webSeenSyncTimer);
        webSeenSyncTimer = 0;
      }
      return;
    }
    lastUserActivityMs = Date.now();
    scheduleWebSeenSync();
    if (dirtyWhileHidden) rerender();
    lastFocusRefreshAt = Date.now();
    checkSseLeadership();
    pollHealth();
    syncStateSilent({ refreshActive: true });
    refreshActiveOnResume();
  });
  window.addEventListener('blur', () => {
    clearWebSeenDwell();
  });
  window.addEventListener('focus', () => {
    const now = Date.now();
    lastUserActivityMs = now;
    scheduleWebSeenSync();
    if (document.hidden || (now - lastFocusRefreshAt) < 2000) return;
    lastFocusRefreshAt = now;
    if (connState() === 'live' && (now - (S.lastSseAt || 0)) < 15_000) {
      const cur = currentSession();
      if (cur && cur.state !== 'ended' && !isSessionOutputFresh(cur, 30_000)) {
        loadSessionOutput(cur, { silent: true });
      }
      return;
    }
    refreshActiveOnResume();
    syncStateSilent();
  });
  window.addEventListener('online', () => {
    lastFocusRefreshAt = Date.now();
    connectSSE();
    pollHealth();
    syncStateSilent({ refreshActive: true });
    refreshActiveOnResume();
  });
}

boot();
