// starfane web console — Session Rollover modal ("接力新开") and lineage UI components
import { effortLabel } from './constants.js';
import { agentTag, btn, emptyState, errText, h, skeleton, span, toast } from './dom.js';
import { L, getLang } from './i18n.js';
import { loadModels, rolloverExecuteApi, rolloverPrepareApi, rolloverRefineApi } from './api.js';
import {
  APP,
  S,
  UI,
  agentDisplayName,
  allSpawnableAgents,
  effortsForModel,
  hostDisplayName,
  hostOf,
  isAgyOrchestratorModel,
  markPendingRewindHandoff,
  modelsForAgent,
  sessionLabel,
  sessionWindowTitle,
  speedTiersForModel,
  stateText,
} from './store.js';

const AGY_DB_COMPACT_THRESHOLD_BYTES = 64 * 1024 * 1024;

let rolloverReqSeq = 0;

function sidOf(s) {
  return String(s?.session_id || s?.id || '').trim();
}

function openSessionById(targetSid) {
  const tid = String(targetSid || '').trim();
  if (!tid) return;
  const openFn = globalThis.window?.APP?.openSession || APP.openSession;
  if (typeof openFn === 'function') openFn(tid);
}

function isAgyDbCompactEligible(prep) {
  if (!prep) return false;
  return Boolean(
    prep.agent === 'agy'
    && !prep.custom_agent
    && Number(prep.agy_db_size_bytes || 0) >= AGY_DB_COMPACT_THRESHOLD_BYTES,
  );
}

function fmtMb(bytes) {
  const n = Number(bytes || 0);
  if (!Number.isFinite(n) || n <= 0) return '0';
  return (n / (1024 * 1024)).toFixed(0);
}

export function estimateApproxTokens(text) {
  const s = String(text || '');
  if (!s) return 0;
  let cjk = 0;
  let other = 0;
  for (let i = 0; i < s.length; i++) {
    const code = s.charCodeAt(i);
    if (
      (code >= 0x4e00 && code <= 0x9fff)
      || (code >= 0x3400 && code <= 0x4dbf)
      || (code >= 0x3000 && code <= 0x303f)
      || (code >= 0xff00 && code <= 0xffef)
    ) {
      cjk++;
    } else if (code > 0x20) {
      other++;
    }
  }
  return Math.max(1, Math.round(cjk * 1.15 + other * 0.28));
}

function fmtApproxTokens(text) {
  const n = estimateApproxTokens(text);
  if (n <= 0) return '0 tokens';
  if (n >= 1000) return `~${(n / 1000).toFixed(1).replace(/\.0$/, '')}K tokens`;
  return `~${n} tokens`;
}

export function canRolloverSession(s) {
  return Boolean(s && !s.is_subagent && s.agent !== 'shell' && s.state !== 'ended');
}

export function resolveRolloverChainHead(s) {
  const startId = sidOf(s);
  let curId = String(s?.rollover_to || '').trim();
  if (!curId) return { targetId: '', targetSession: null, hops: 0 };
  const visited = new Set(startId ? [startId] : []);
  let lastId = '';
  let lastSess = null;
  let hops = 0;
  while (curId && !visited.has(curId) && hops < 32) {
    visited.add(curId);
    hops++;
    lastId = curId;
    const nextSess = S.sessions?.get?.(curId) || null;
    lastSess = nextSess;
    const nextTo = String(nextSess?.rollover_to || '').trim();
    if (!nextTo || visited.has(nextTo)) break;
    curId = nextTo;
  }
  return { targetId: lastId, targetSession: lastSess, hops };
}

function peerShortLabel(peer, fallbackId) {
  if (!peer) return fallbackId ? fallbackId.slice(0, 12) : '';
  return sessionWindowTitle(peer) || sessionLabel(peer) || fallbackId.slice(0, 12);
}

export function computeSessionLineageSig(s) {
  const sid = sidOf(s);
  const fromId = String(s?.rollover_from || '').trim();
  const toId = String(s?.rollover_to || '').trim();
  if (!fromId && !toId) return `${getLang()}|${sid}|none`;
  const pred = fromId ? S.sessions?.get?.(fromId) || null : null;
  const head = toId ? resolveRolloverChainHead(s) : { targetId: '', targetSession: null, hops: 0 };
  const predLbl = pred ? peerShortLabel(pred, fromId) : '';
  const headLbl = head.targetSession ? peerShortLabel(head.targetSession, head.targetId) : '';
  return [
    getLang(),
    sid,
    fromId,
    pred?.state || '',
    predLbl,
    toId,
    head.targetId,
    head.hops,
    head.targetSession?.state || '',
    headLbl,
  ].join('|');
}

export function buildSessionLineagePills(s) {
  const fromId = String(s?.rollover_from || '').trim();
  const toId = String(s?.rollover_to || '').trim();
  if (!fromId && !toId) return [];
  const pills = [];
  if (fromId) {
    const pred = S.sessions?.get?.(fromId) || null;
    const predName = peerShortLabel(pred, fromId);
    const predState = pred?.state ? ` · ${stateText(pred.state)}` : '';
    pills.push(h('button', {
      type: 'button',
      class: 'ws-lineage-pill is-prev',
      'data-lineage-target': fromId,
      'aria-label': L('前序会话', 'Predecessor'),
      title: L(
        `前序会话：${predName}（${fromId}${predState}）· 点击以只读视图打开（0 CLI 内存）`,
        `Predecessor: ${predName} (${fromId}${predState}) · Click to open read-only (0 CLI RAM)`,
      ),
      onclick: (e) => {
        e?.stopPropagation?.();
        UI.outputMode = 'reading';
        openSessionById(fromId);
      },
    }, span('ws-lineage-ico', '↩'), span('ws-lineage-lbl', L('前序会话', 'Predecessor'))));
  }
  if (toId) {
    const { targetId, targetSession, hops } = resolveRolloverChainHead(s);
    const finalId = targetId || toId;
    const nextName = peerShortLabel(targetSession, finalId);
    const nextState = targetSession?.state ? ` · ${stateText(targetSession.state)}` : '';
    const hopNote = hops > 1 ? L(`（共接力 ${hops} 次）`, ` (${hops} hops)`) : '';
    pills.push(h('button', {
      type: 'button',
      class: 'ws-lineage-pill is-next',
      'data-lineage-target': finalId,
      'aria-label': L('当前接力会话', 'Active successor'),
      title: L(
        `当前接力会话：${nextName}（${finalId}${nextState}）${hopNote}`,
        `Active successor: ${nextName} (${finalId}${nextState})${hopNote}`,
      ),
      onclick: (e) => {
        e?.stopPropagation?.();
        openSessionById(finalId);
      },
    }, span('ws-lineage-ico', '↪'), span('ws-lineage-lbl', L('当前接力会话', 'Active Successor'))));
  }
  return pills;
}

export function buildTimelineLineageBanner(s) {
  const fromId = String(s?.rollover_from || '').trim();
  const toId = String(s?.rollover_to || '').trim();
  if (!fromId && !toId) return null;

  const pred = fromId ? S.sessions?.get?.(fromId) || null : null;
  const predName = fromId ? peerShortLabel(pred, fromId) : '';
  const head = toId ? resolveRolloverChainHead(s) : { targetId: '', targetSession: null, hops: 0 };
  const nextName = head.targetId ? peerShortLabel(head.targetSession, head.targetId) : '';
  const isSuperseded = Boolean(toId);

  const actions = [];
  if (fromId) {
    actions.push(h('button', {
      type: 'button',
      class: 'btn ghost sm ws-lineage-jump',
      'data-lineage-jump': fromId,
      onclick: () => {
        UI.outputMode = 'reading';
        openSessionById(fromId);
      },
    }, L('↩ 翻阅前序会话', '↩ Read Predecessor')));
  }
  if (toId) {
    const finalId = head.targetId || toId;
    actions.push(h('button', {
      type: 'button',
      class: 'btn primary sm ws-lineage-jump',
      'data-lineage-jump': finalId,
      onclick: () => openSessionById(finalId),
    }, L('↪ 前往当前接力会话', '↪ Jump to Successor')));
  }

  let desc;
  if (fromId && toId) {
    desc = L(
      `此会话承接自「${predName}」，并已接力至「${nextName}」${head.hops > 1 ? `（最新第 ${head.hops} 代）` : ''}。`,
      `Rolled over from "${predName}" and succeeded by "${nextName}"${head.hops > 1 ? ` (${head.hops} hops)` : ''}.`,
    );
  } else if (toId) {
    desc = L(
      `该会话已接力至「${nextName}」${head.hops > 1 ? `（共接力 ${head.hops} 次）` : ''}；当前处于只读历史视角（0 CLI 内存）。`,
      `This session has been rolled over to "${nextName}"${head.hops > 1 ? ` (${head.hops} hops)` : ''}; viewing history read-only (0 CLI RAM).`,
    );
  } else {
    desc = L(
      `已承接自前序会话「${predName}」${pred?.state ? `（${stateText(pred.state)}）` : ''}，可随时零内存翻阅完整历史。`,
      `Continuing from predecessor "${predName}"${pred?.state ? ` (${stateText(pred.state)})` : ''}; full history available read-only (0 CLI RAM).`,
    );
  }

  return h('div', { class: `ws-lineage-banner${isSuperseded ? ' is-superseded' : ''}` },
    h('div', { class: 'ws-lineage-banner-main' },
      span(
        `tag ${isSuperseded ? 'soft-rolled-over' : 'soft-blue'}`,
        isSuperseded ? L('已接力', 'Rolled over') : L('接力承接', 'Rollover Chain'),
      ),
      h('span', { class: 'ws-lineage-banner-text' }, desc)),
    h('div', { class: 'ws-lineage-banner-acts' }, actions));
}

function abortActiveRefine(state = UI.rollover) {
  if (state?.abortController) {
    try {
      state.abortController.abort();
    } catch { /* ignore abort errors */ }
    state.abortController = null;
  }
}

export function abortRolloverRefine() {
  const st = UI.rollover;
  if (!st) return;
  abortActiveRefine(st);
  if (st.refineState === 'running') {
    st.refineState = 'stopped';
  }
}

export function closeRolloverModal() {
  abortActiveRefine(UI.rollover);
  UI.rollover = null;
  if (UI.modal === 'rollover') {
    UI.modal = null;
  }
  APP.schedule?.();
}

export function handleRolloverSummaryInput(nextVal, state = UI.rollover) {
  if (!state) return;
  state.summaryMd = String(nextVal ?? '');
  state.userEdited = true;
}

export function applyPendingAiSummary(state = UI.rollover) {
  if (!state || !state.pendingAiSummary) return false;
  state.summaryMd = state.pendingAiSummary;
  state.pendingAiSummary = null;
  if (state.pendingAiSuggestedMemory && !state.memoryEdited) {
    const sug = state.pendingAiSuggestedMemory;
    if (sug.title) state.memoryTitle = sug.title;
    if (sug.content) state.memoryContent = sug.content;
    if (Array.isArray(sug.tags)) state.memoryTags = sug.tags.join(', ');
  }
  state.pendingAiSuggestedMemory = null;
  state.userEdited = false;
  state.editorRev = (state.editorRev || 0) + 1;
  APP.schedule?.();
  return true;
}

export async function startRolloverRefine(state = UI.rollover) {
  if (!state || state !== UI.rollover) return;
  abortActiveRefine(state);
  const ctl = new AbortController();
  const reqSeq = state.reqSeq;
  state.abortController = ctl;
  state.refineState = 'running';
  state.refineErr = '';
  state.pendingAiSummary = null;
  state.pendingAiSuggestedMemory = null;
  APP.schedule?.();

  const seedMd = state.userEdited ? state.summaryMd : (state.deterministicMd || state.summaryMd);
  try {
    const res = await rolloverRefineApi(state.sid, { summary_md: seedMd }, { signal: ctl.signal });
    if (UI.rollover !== state || state.reqSeq !== reqSeq || state.abortController !== ctl || ctl.signal.aborted) {
      return;
    }
    state.abortController = null;
    if (res?.refined && typeof res.summary_md === 'string' && res.summary_md.trim()) {
      state.refineState = 'done';
      state.refineBy = res.refined_by || '';
      if (state.userEdited) {
        // Edit-safety invariant: never clobber user edits; surface 1-click banner instead.
        state.pendingAiSummary = res.summary_md;
        state.pendingAiSuggestedMemory = res.suggested_memory || null;
      } else {
        state.summaryMd = res.summary_md;
        state.editorRev = (state.editorRev || 0) + 1;
        if (res.suggested_memory && !state.memoryEdited) {
          const sug = res.suggested_memory;
          if (sug.title) state.memoryTitle = sug.title;
          if (sug.content) state.memoryContent = sug.content;
          if (Array.isArray(sug.tags)) state.memoryTags = sug.tags.join(', ');
        }
      }
    } else if (res?.refined === false) {
      state.refineState = 'unavailable';
      state.refineErr = res.fallback_reason || '';
    } else {
      state.refineState = 'error';
      state.refineErr = L('未返回有效的提炼摘要', 'No refined summary returned');
    }
    APP.schedule?.();
  } catch (e) {
    if (UI.rollover !== state || state.reqSeq !== reqSeq) return;
    if (state.abortController === ctl) state.abortController = null;
    if (ctl.signal.aborted || e?.code === 'aborted') {
      state.refineState = 'stopped';
    } else {
      state.refineState = 'error';
      state.refineErr = errText(e);
    }
    APP.schedule?.();
  }
}

export async function openRolloverModal(sid) {
  const targetSid = String(sid || '').trim();
  if (!targetSid) return;
  abortActiveRefine(UI.rollover);
  const s = S.sessions?.get?.(targetSid) || null;
  const hostId = s ? hostOf(s) : 'local';
  const seq = ++rolloverReqSeq;
  const state = {
    sid: targetSid,
    hostId,
    phase: 'preparing',
    error: '',
    submitErr: '',
    submitting: false,
    prep: null,
    mode: 'in_place',
    windowName: '',
    agent: s?.custom_agent || s?.agent || 'claude',
    model: s?.model || '',
    effort: s?.effort || '',
    serviceTier: s?.service_tier || 'default',
    agyOrchestrator: s?.agy_orchestrator ? { ...s.agy_orchestrator } : null,
    summaryMd: '',
    deterministicMd: '',
    userEdited: false,
    editorRev: 0,
    refineState: 'idle',
    refineBy: '',
    refineErr: '',
    pendingAiSummary: null,
    pendingAiSuggestedMemory: null,
    saveToMemory: false,
    memoryTitle: '',
    memoryContent: '',
    memoryTags: '',
    memoryEdited: false,
    compactOldAgyDb: false,
    footerOpen: false,
    abortController: null,
    reqSeq: seq,
  };
  UI.rollover = state;
  UI.modal = 'rollover';
  UI.mobileSessionsOpen = false;
  APP.schedule?.();

  if (typeof loadModels === 'function') {
    Promise.resolve(loadModels(hostId)).catch(() => { /* ignore background catalog fetch failure */ });
  }

  try {
    const prep = await rolloverPrepareApi(targetSid);
    if (UI.rollover !== state || state.reqSeq !== seq) return;
    if (!prep || typeof prep !== 'object') {
      throw new Error(L('接力准备响应为空', 'Empty rollover prepare response'));
    }
    state.prep = prep;
    state.hostId = prep.host_id || state.hostId;
    state.phase = 'ready';
    state.mode = prep.can_in_place === false ? 'side_by_side' : 'in_place';
    const baseWin = String(prep.window_name || sessionWindowTitle(s) || prep.agent || 'session').trim();
    state.windowName = `${baseWin}-next`;
    state.agent = prep.custom_agent || prep.agent || state.agent;
    state.model = prep.model || '';
    state.effort = prep.effort || '';
    state.serviceTier = prep.service_tier || 'default';
    state.agyOrchestrator = prep.agy_orchestrator ? { ...prep.agy_orchestrator } : null;
    state.deterministicMd = String(prep.summary_md || '');
    state.summaryMd = state.deterministicMd;
    state.userEdited = false;
    if (prep.suggested_memory && typeof prep.suggested_memory === 'object') {
      state.memoryTitle = String(prep.suggested_memory.title || '');
      state.memoryContent = String(prep.suggested_memory.content || '');
      state.memoryTags = Array.isArray(prep.suggested_memory.tags)
        ? prep.suggested_memory.tags.join(', ')
        : '';
    }
    state.compactOldAgyDb = isAgyDbCompactEligible(prep);
    APP.schedule?.();

    if (prep.refiner_available !== false && UI.modal === 'rollover' && UI.rollover === state) {
      startRolloverRefine(state);
    }
  } catch (e) {
    if (UI.rollover !== state || state.reqSeq !== seq) return;
    state.phase = 'error';
    state.error = errText(e);
    APP.schedule?.();
  }
}

export function computeRolloverModalSig() {
  const st = UI.rollover;
  if (!st) return `${getLang()}|rollover|empty`;
  const mInfo = modelsForAgent(st.agent, st.hostId);
  const modelIdsSig = (mInfo?.models || []).map((m) => m.id).join(',');
  const orchSig = st.agyOrchestrator
    ? `${st.agyOrchestrator.planner_model || ''}:${st.agyOrchestrator.planner_effort || ''}->${st.agyOrchestrator.executor_model || ''}:${st.agyOrchestrator.executor_effort || ''}`
    : '';
  return [
    getLang(),
    st.sid,
    st.reqSeq,
    st.phase,
    st.error,
    st.submitErr,
    st.submitting ? 1 : 0,
    st.mode,
    st.agent,
    st.model,
    st.effort,
    st.serviceTier,
    orchSig,
    modelIdsSig,
    S.modelsLoading?.has?.(st.hostId) ? 1 : 0,
    st.refineState,
    st.refineBy,
    st.refineErr,
    st.pendingAiSummary ? 1 : 0,
    st.editorRev || 0,
    st.saveToMemory ? 1 : 0,
    st.compactOldAgyDb ? 1 : 0,
    st.footerOpen ? 1 : 0,
    st.prep?.agy_db_size_bytes || 0,
    st.prep?.can_in_place === false ? 0 : 1,
    UI.busy?.has?.(`rollover:${st.sid}`) ? 1 : 0,
  ].join('|');
}

function buildRolloverModelBar(st) {
  const agents = allSpawnableAgents();
  const mInfo = modelsForAgent(st.agent, st.hostId);
  const models = Array.isArray(mInfo?.models) ? mInfo.models : [];
  const curModel = st.model || mInfo.default || models[0]?.id || '';
  const hasCurInList = !curModel || models.some((m) => m.id === curModel);
  const modelOpts = hasCurInList
    ? models.map((m) => [m.id, m.label || m.id])
    : [[curModel, curModel], ...models.map((m) => [m.id, m.label || m.id])];
  const isOrch = st.agent === 'agy' && isAgyOrchestratorModel(curModel);
  const effs = isOrch ? [] : effortsForModel(mInfo, curModel);
  const curEff = isOrch ? '' : (effs.includes(st.effort) ? st.effort : (st.effort || (effs.includes(mInfo.default_effort) ? mInfo.default_effort : (effs[0] || ''))));
  const speedTiers = st.agent === 'codex' ? speedTiersForModel(mInfo, curModel) : [];
  const curTier = st.agent === 'codex' ? (speedTiers.includes(st.serviceTier) ? st.serviceTier : 'default') : 'default';

  const agentSel = h('select', {
    class: 'inp sm',
    'data-rollover-field': 'agent',
    onchange: (e) => {
      const nextAg = e.target.value;
      const nextInfo = modelsForAgent(nextAg, st.hostId);
      st.agent = nextAg;
      st.model = nextInfo.default || nextInfo.models?.[0]?.id || '';
      const nextEffs = effortsForModel(nextInfo, st.model);
      st.effort = nextEffs.includes(nextInfo.default_effort) ? nextInfo.default_effort : (nextEffs[0] || '');
      st.serviceTier = nextAg === 'codex' ? (nextInfo.default_speed_tier || 'default') : 'default';
      st.agyOrchestrator = nextAg === 'agy' && isAgyOrchestratorModel(st.model) && nextInfo.default_orchestrator
        ? { ...nextInfo.default_orchestrator }
        : null;
      APP.schedule?.();
    },
  }, agents.map((ag) => h('option', { value: ag, selected: ag === st.agent }, agentDisplayName(ag))));

  const modelSel = h('select', {
    class: 'inp sm',
    'data-rollover-field': 'model',
    onchange: (e) => {
      const nextM = e.target.value;
      st.model = nextM;
      if (st.agent === 'agy' && isAgyOrchestratorModel(nextM)) {
        st.effort = '';
        if (!st.agyOrchestrator) {
          st.agyOrchestrator = mInfo.default_orchestrator
            ? { ...mInfo.default_orchestrator }
            : {
              planner_model: 'gemini-4-neon',
              planner_effort: 'xhigh',
              executor_model: 'gemini-helium',
              executor_effort: 'high',
            };
        }
      } else {
        st.agyOrchestrator = null;
        const nextEffs = effortsForModel(mInfo, nextM);
        if (!nextEffs.length) st.effort = '';
        else if (!nextEffs.includes(st.effort)) st.effort = nextEffs.includes(mInfo.default_effort) ? mInfo.default_effort : nextEffs[0];
      }
      if (st.agent === 'codex') {
        const nextTiers = speedTiersForModel(mInfo, nextM);
        if (!nextTiers.includes(st.serviceTier)) st.serviceTier = 'default';
      }
      APP.schedule?.();
    },
  }, modelOpts.length
    ? modelOpts.map(([id, lbl]) => h('option', { value: id, selected: id === curModel }, lbl))
    : [h('option', { value: '' }, L('默认模型', 'Default model'))]);

  const effOpts = isOrch
    ? [['', L('固定（双模型）', 'Fixed (dual-model)')]]
    : (effs.length ? effs.map((e) => [e, effortLabel(e)]) : [['', L('默认强度', 'Default effort')]]);
  const effSel = h('select', {
    class: 'inp sm',
    disabled: isOrch || !effs.length,
    'data-rollover-field': 'effort',
    onchange: (e) => {
      st.effort = e.target.value;
      APP.schedule?.();
    },
  }, effOpts.map(([id, lbl]) => h('option', { value: id, selected: id === curEff }, lbl)));

  const tierSel = st.agent === 'codex' && speedTiers.length > 1
    ? h('select', {
      class: 'inp sm',
      'data-rollover-field': 'service-tier',
      onchange: (e) => {
        st.serviceTier = e.target.value;
        APP.schedule?.();
      },
    }, [
      ['default', L('标准速度', 'Standard')],
      ...(speedTiers.includes('fast') ? [['fast', 'Fast (2x)']] : []),
      ...(speedTiers.includes('ultrafast') ? [['ultrafast', 'Ultrafast']] : []),
    ].map(([id, lbl]) => h('option', { value: id, selected: id === curTier }, lbl)))
    : null;

  let orchRow = null;
  if (isOrch && st.agyOrchestrator) {
    const nonOrch = models.filter((m) => !isAgyOrchestratorModel(m.id));
    const orchChoices = nonOrch.length ? nonOrch : [
      { id: 'gemini-4-neon', label: 'Gemini Neon', efforts: ['low', 'medium', 'high', 'xhigh'] },
      { id: 'gemini-helium', label: 'Gemini Helium', efforts: ['low', 'medium', 'high', 'xhigh'] },
    ];
    const mkRole = (label, mKey, eKey) => {
      const mVal = st.agyOrchestrator[mKey] || orchChoices[0].id;
      const rEffs = effortsForModel({ models: orchChoices, efforts: ['low', 'medium', 'high'] }, mVal);
      const eVal = rEffs.includes(st.agyOrchestrator[eKey]) ? st.agyOrchestrator[eKey] : (rEffs[0] || 'high');
      return h('div', { class: 'rollover-orch-pair' },
        span('muted', label),
        h('select', {
          class: 'inp sm',
          onchange: (e) => {
            const nm = e.target.value;
            const ne = effortsForModel({ models: orchChoices, efforts: ['low', 'medium', 'high'] }, nm);
            st.agyOrchestrator = {
              ...st.agyOrchestrator,
              [mKey]: nm,
              [eKey]: ne.includes(eVal) ? eVal : (ne[0] || 'high'),
            };
            APP.schedule?.();
          },
        }, orchChoices.map((m) => h('option', { value: m.id, selected: m.id === mVal }, m.label || m.id))),
        h('select', {
          class: 'inp sm',
          onchange: (e) => {
            st.agyOrchestrator = { ...st.agyOrchestrator, [eKey]: e.target.value };
            APP.schedule?.();
          },
        }, (rEffs.length ? rEffs : ['high']).map((ef) => h('option', { value: ef, selected: ef === eVal }, effortLabel(ef)))));
    };
    orchRow = h('div', { class: 'rollover-orch-row' },
      mkRole(L('Planner', 'Planner'), 'planner_model', 'planner_effort'),
      mkRole(L('Executor', 'Executor'), 'executor_model', 'executor_effort'));
  }

  return h('div', { class: 'rollover-model-bar' },
    h('div', { class: 'rollover-sec-head' },
      h('label', { class: 'lbl', style: 'margin:0' }, L('目标 Agent / 模型 / 强度', 'Target Agent / Model / Effort')),
      h('button', {
        type: 'button',
        class: 'btn ghost xs',
        disabled: S.modelsLoading?.has?.(st.hostId),
        onclick: () => loadModels(st.hostId, { force: true }),
      }, S.modelsLoading?.has?.(st.hostId) ? '…' : L('↻ 刷新模型', '↻ Refresh'))),
    h('div', { class: 'rollover-model-grid' }, agentSel, modelSel, effSel, tierSel),
    orchRow);
}

async function submitRollover(st) {
  if (!st || st.submitting) return;
  const trimmedSummary = st.summaryMd.trim();
  if (!trimmedSummary) {
    st.submitErr = L('请填写交接摘要后再接力新开。', 'Please provide a handoff summary before rolling over.');
    APP.schedule?.();
    return;
  }
  abortActiveRefine(st);
  st.submitting = true;
  st.submitErr = '';
  const busyKey = `rollover:${st.sid}`;
  UI.busy?.add?.(busyKey);
  APP.schedule?.();

  const useMem = Boolean(st.saveToMemory && st.memoryContent.trim());
  const isOrch = st.agent === 'agy' && isAgyOrchestratorModel(st.model);
  const payload = {
    mode: st.mode,
    summary_md: trimmedSummary,
    ...(st.mode === 'side_by_side' && st.windowName.trim() ? { window_name: st.windowName.trim() } : {}),
    ...(st.agent ? { agent: st.agent } : {}),
    ...(st.model ? { model: st.model } : {}),
    ...(!isOrch && st.effort ? { effort: st.effort } : {}),
    ...(st.agent === 'codex' && st.serviceTier && st.serviceTier !== 'default' ? { service_tier: st.serviceTier } : {}),
    ...(isOrch && st.agyOrchestrator ? { agy_orchestrator: st.agyOrchestrator } : {}),
    save_to_memory: useMem,
    ...(useMem ? {
      memory_title: st.memoryTitle.trim() || undefined,
      memory_content: st.memoryContent.trim(),
      memory_tags: st.memoryTags.split(',').map((t) => t.trim()).filter(Boolean),
    } : {}),
    compact_old_agy_db: Boolean(st.mode === 'in_place' && isAgyDbCompactEligible(st.prep) && st.compactOldAgyDb),
  };

  try {
    const res = await rolloverExecuteApi(st.sid, payload);
    if (!res?.new_session_id) {
      throw new Error(L('接力新开未返回新会话 ID', 'Rollover did not return a new session ID'));
    }
    markPendingRewindHandoff(res.new_session_id, res.new_pane_id);
    UI.outputMode = 'reading';
    toast(
      st.mode === 'in_place'
        ? L('已原位接力新开，正在注入交接上下文…', 'Rolled over in-place; injecting handoff context…')
        : L('已并排新建接力窗口，正在注入交接上下文…', 'Opened side-by-side successor; injecting handoff context…'),
      'ok',
    );
    closeRolloverModal();
    openSessionById(res.new_session_id);
  } catch (e) {
    st.submitting = false;
    st.submitErr = errText(e);
    APP.schedule?.();
  } finally {
    UI.busy?.delete?.(busyKey);
    APP.schedule?.();
  }
}

export function renderRolloverModal(modal) {
  if (!modal) return;
  const st = UI.rollover;
  if (!st) {
    modal.replaceChildren(
      h('div', { class: 'modal-shell rollover-modal-shell' },
        h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
        h('div', { class: 'modal-head' },
          h('h3', null, L('⇄ 接力新开（继承记忆）', '⇄ Rollover Session')),
          btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeRolloverModal })),
        h('div', { class: 'modal-body' },
          emptyState(L('未选择会话', 'No session selected'), L('请从工作区头部或详情抽屉发起接力新开。', 'Launch rollover from the workspace header or session drawer.')))));
    return;
  }

  const s = S.sessions?.get?.(st.sid) || null;
  const prep = st.prep;
  const rawWinName = String(prep?.window_name || (s ? sessionWindowTitle(s) : '') || prep?.agent || 'session').trim();
  const displayName = s ? sessionLabel(s) : rawWinName;

  const head = h('div', { class: 'modal-head' },
    h('div', { class: 'rollover-head-title' },
      h('h3', null, L('⇄ 接力新开（继承记忆）', '⇄ Rollover Session')),
      h('div', { class: 'rollover-head-sub' },
        s ? agentTag(s) : null,
        h('span', { class: 'trunc' }, displayName),
        span('tag', hostDisplayName(st.hostId, s)))),
    btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: closeRolloverModal }));

  if (st.phase === 'preparing') {
    modal.replaceChildren(
      h('div', { class: 'modal-shell rollover-modal-shell' },
        h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
        head,
        h('div', { class: 'modal-body stack' },
          h('div', { class: 'muted', style: 'font-size:13px' }, L('正在快速提取会话目标、工作区 Git 状态与项目长期记忆…', 'Extracting session goals, Git status, and project memory…')),
          skeleton(5)),
        h('div', { class: 'modal-foot' },
          btn(L('取消', 'Cancel'), { cls: 'ghost', onclick: closeRolloverModal }))));
    return;
  }

  if (st.phase === 'error') {
    modal.replaceChildren(
      h('div', { class: 'modal-shell rollover-modal-shell' },
        h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
        head,
        h('div', { class: 'modal-body stack' },
          h('div', { class: 'callout err' }, st.error || L('准备接力上下文失败', 'Failed to prepare rollover context'))),
        h('div', { class: 'modal-foot' },
          btn(L('重试', 'Retry'), { onclick: () => openRolloverModal(st.sid) }),
          btn(L('关闭', 'Close'), { cls: 'primary', onclick: closeRolloverModal }))));
    return;
  }

  const canInPlace = prep?.can_in_place !== false;
  const dbEligible = isAgyDbCompactEligible(prep);
  const dbMb = fmtMb(prep?.agy_db_size_bytes);

  const modeCards = h('div', { class: 'rollover-mode-grid', role: 'radiogroup' },
    h('button', {
      type: 'button',
      class: `rollover-mode-card${st.mode === 'in_place' ? ' is-selected' : ''}`,
      disabled: !canInPlace,
      'aria-pressed': st.mode === 'in_place' ? 'true' : 'false',
      'data-rollover-mode': 'in_place',
      onclick: () => {
        if (!canInPlace || st.mode === 'in_place') return;
        st.mode = 'in_place';
        APP.schedule?.();
      },
    },
    h('div', { class: 'rollover-mode-title' },
      span('rollover-mode-radio', st.mode === 'in_place' ? '●' : '○'),
      h('strong', null, L('方案 A：原位换血', 'Option A: In-Place Swap')),
      span('tag soft-blue', L('默认推荐', 'Recommended'))),
    h('div', { class: 'rollover-mode-desc' },
      canInPlace
        ? L(
          `休眠旧进程释放内存，在原窗口 (${rawWinName}) 原地启动全新上下文；旧会话保留在侧栏休眠区可随时翻阅或新窗口唤醒`,
          `Suspend old process to free RAM and start fresh context in-place (${rawWinName}); old session stays readable & resumable in sidebar.`,
        )
        : L('当前会话不支持原位换血，请使用方案 B 并排新开窗口。', 'In-place swap is unavailable for this session; use Option B side-by-side.'))),
    h('button', {
      type: 'button',
      class: `rollover-mode-card${st.mode === 'side_by_side' ? ' is-selected' : ''}`,
      'aria-pressed': st.mode === 'side_by_side' ? 'true' : 'false',
      'data-rollover-mode': 'side_by_side',
      onclick: () => {
        if (st.mode === 'side_by_side') return;
        st.mode = 'side_by_side';
        APP.schedule?.();
      },
    },
    h('div', { class: 'rollover-mode-title' },
      span('rollover-mode-radio', st.mode === 'side_by_side' ? '●' : '○'),
      h('strong', null, L('方案 B：并排新开窗口', 'Option B: Side-by-Side Window'))),
    h('div', { class: 'rollover-mode-desc' },
      L(
        `保留旧会话运行，新建 ${rawWinName}-next 窗口接力`,
        `Keep the old session running and launch ${rawWinName}-next alongside it.`,
      ))));

  const windowNameInput = st.mode === 'side_by_side'
    ? h('div', { class: 'rollover-win-name-row' },
      h('label', { class: 'lbl', style: 'margin:0' }, L('新窗口名称', 'New Window Name')),
      h('input', {
        type: 'text',
        class: 'inp sm mono grow',
        value: st.windowName,
        placeholder: `${rawWinName}-next`,
        'data-rollover-field': 'window-name',
        oninput: (e) => { st.windowName = e.target.value; },
      }))
    : null;

  const tokenBadge = h('span', { class: 'tag mono rollover-tok-badge' }, fmtApproxTokens(st.summaryMd));
  const resetBtn = btn(L('重置为快速模板', 'Reset to fast digest'), {
    cls: 'ghost xs',
    onclick: () => {
      st.summaryMd = st.deterministicMd;
      st.userEdited = false;
      st.pendingAiSummary = null;
      st.editorRev = (st.editorRev || 0) + 1;
      APP.schedule?.();
    },
  });
  resetBtn.hidden = st.summaryMd === st.deterministicMd;
  const taEl = h('textarea', {
    class: 'inp mono rollover-textarea',
    rows: '10',
    'data-rollover-field': 'summary',
    placeholder: L('在此编辑要交给新会话的高密度上下文摘要…', 'Edit the compact handoff summary for the new session…'),
    oninput: (e) => {
      handleRolloverSummaryInput(e.target.value, st);
      tokenBadge.textContent = fmtApproxTokens(st.summaryMd);
      resetBtn.hidden = st.summaryMd === st.deterministicMd;
    },
  });
  taEl.value = st.summaryMd;

  let refinePill = null;
  if (st.refineState === 'running') {
    refinePill = h('span', { class: 'rollover-refine-pill is-running' },
      L('✨ AI 提炼中…', '✨ Refining…'),
      h('button', {
        type: 'button',
        class: 'rollover-inline-act',
        onclick: () => {
          abortRolloverRefine();
          APP.schedule?.();
        },
      }, L('停止', 'Stop')));
  } else if (st.refineState === 'done') {
    refinePill = h('span', { class: 'rollover-refine-pill is-done' },
      L(`✨ AI 已提炼${st.refineBy ? ` (${st.refineBy})` : ''}`, `✨ Refined${st.refineBy ? ` (${st.refineBy})` : ''}`));
  } else if (st.refineState === 'unavailable') {
    refinePill = h('span', {
      class: 'rollover-refine-pill is-muted',
      title: st.refineErr || L('本机暂无可用 AI 提炼 CLI，已使用快速确定性摘要', 'No local refiner CLI available; using deterministic digest'),
    }, L('快速模板', 'Fast digest'));
  } else if (st.refineState === 'error') {
    refinePill = h('span', {
      class: 'rollover-refine-pill is-err',
      title: st.refineErr,
    }, L('AI 提炼失败', 'Refine failed'));
  }

  const aiReadyBanner = st.pendingAiSummary
    ? h('div', { class: 'rollover-ai-banner', 'data-rollover-ai-banner': '1' },
      h('button', {
        type: 'button',
        class: 'rollover-ai-apply',
        onclick: () => applyPendingAiSummary(st),
      }, L('✨ AI 高密度版已就绪 · 点击应用', '✨ AI condensed summary ready · Click to apply')),
      h('button', {
        type: 'button',
        class: 'btn ghost xs',
        title: L('保留我当前的编辑', 'Keep my edits'),
        onclick: () => {
          st.pendingAiSummary = null;
          st.pendingAiSuggestedMemory = null;
          APP.schedule?.();
        },
      }, '×'))
    : null;

  const memoryFields = st.saveToMemory
    ? h('div', { class: 'rollover-memory-fields' },
      h('input', {
        type: 'text',
        class: 'inp sm',
        value: st.memoryTitle,
        placeholder: L('记忆标题（如：项目架构约定）', 'Memory title'),
        'data-rollover-field': 'memory-title',
        oninput: (e) => { st.memoryTitle = e.target.value; st.memoryEdited = true; },
      }),
      (() => {
        const memTa = h('textarea', {
          class: 'inp sm',
          rows: '3',
          placeholder: L('写入项目长期记忆的核心约定或结论…', 'Reusable conventions or decisions to save…'),
          'data-rollover-field': 'memory-content',
          oninput: (e) => { st.memoryContent = e.target.value; st.memoryEdited = true; },
        });
        memTa.value = st.memoryContent;
        return memTa;
      })(),
      h('input', {
        type: 'text',
        class: 'inp sm mono',
        value: st.memoryTags,
        placeholder: L('标签（逗号分隔，可选）', 'Tags (comma-separated, optional)'),
        'data-rollover-field': 'memory-tags',
        oninput: (e) => { st.memoryTags = e.target.value; st.memoryEdited = true; },
      }))
    : null;

  const compactCheckbox = dbEligible && st.mode === 'in_place'
    ? h('label', { class: 'rollover-check-row is-compact' },
      h('input', {
        type: 'checkbox',
        checked: st.compactOldAgyDb,
        'data-rollover-field': 'compact-agy-db',
        onchange: (e) => { st.compactOldAgyDb = Boolean(e.target.checked); APP.schedule?.(); },
      }),
      h('span', null, L(
        `休眠后自动压缩旧会话膨胀数据库 (当前 ${dbMb} MB，回收碎片空间)`,
        `Auto-compact bloated old AGY DB after suspend (${dbMb} MB, reclaim slack)`,
      )))
    : null;

  const footerPreview = prep?.lineage_footer_md
    ? h('details', {
      class: 'rollover-footer-preview',
      open: st.footerOpen,
      ontoggle: (e) => { st.footerOpen = Boolean(e.currentTarget?.open); },
    },
    h('summary', null, L('自动附加的前序会话按需索引（只读指针）', 'Auto-appended lineage pointer footer (read-only)')),
    h('pre', { class: 'code-block rollover-footer-pre' }, prep.lineage_footer_md))
    : null;

  const busySubmit = st.submitting || Boolean(UI.busy?.has?.(`rollover:${st.sid}`));

  modal.replaceChildren(
    h('div', { class: 'modal-shell rollover-modal-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      head,
      h('div', { class: 'modal-body stack' },
        modeCards,
        windowNameInput,
        buildRolloverModelBar(st),
        h('div', { class: 'stack-xs' },
          h('div', { class: 'rollover-summary-head' },
            h('div', { class: 'row', style: 'gap:6px;flex-wrap:wrap' },
              h('label', { class: 'lbl', style: 'margin:0' }, L('交接摘要（Markdown · 可直接编辑）', 'Handoff Summary (Markdown · Editable)')),
              tokenBadge,
              refinePill),
            h('div', { class: 'row', style: 'gap:4px;flex-wrap:wrap' },
              st.refineState !== 'running'
                ? btn(L('↻ 重新 AI 提炼', '↻ Re-run AI Refine'), {
                  cls: 'ghost xs',
                  onclick: () => startRolloverRefine(st),
                })
                : null,
              resetBtn)),
          aiReadyBanner,
          taEl),
        h('div', { class: 'rollover-check-card' },
          h('label', { class: 'rollover-check-row' },
            h('input', {
              type: 'checkbox',
              checked: st.saveToMemory,
              'data-rollover-field': 'save-memory',
              onchange: (e) => { st.saveToMemory = Boolean(e.target.checked); APP.schedule?.(); },
            }),
            h('span', null, L('同时将核心约定写入项目长期记忆 (Starfane Memory)', 'Also save core conventions to Starfane Memory'))),
          memoryFields,
          compactCheckbox),
        footerPreview),
      st.submitErr ? h('div', { class: 'spawn-err-slot' }, h('div', { class: 'callout err' }, st.submitErr)) : null,
      h('div', { class: 'modal-foot' },
        btn(L('取消', 'Cancel'), { cls: 'ghost', disabled: busySubmit, onclick: closeRolloverModal }),
        btn(busySubmit ? L('正在接力新开…', 'Rolling over…') : L('⇄ 立即接力新开', '⇄ Rollover Now'), {
          cls: 'primary',
          disabled: busySubmit,
          busyKey: `rollover:${st.sid}`,
          onclick: () => submitRollover(st),
        }))));
}
