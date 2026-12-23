// starfane web console — DOM builders, formatters, and shared UI primitives
import { AGENTS, TOAST_MS, isIndefiniteMute, levelLabel } from './constants.js';
import { L, localeTag } from './i18n.js';
import { S, UI, APP, customAgentSpec, sessionAgentId, stageName, stateText } from './store.js';

export const $ = (s, r = document) => r.querySelector(s);

export function append(el, kids) {
  for (const k of kids) {
    if (k == null || k === false) continue;
    if (Array.isArray(k)) append(el, k);
    else if (k instanceof Node) el.appendChild(k);
    else el.appendChild(document.createTextNode(String(k)));
  }
}

export function h(tag, props, ...kids) {
  const el = document.createElement(tag);
  let value;
  if (props) {
    for (const [k, v] of Object.entries(props)) {
      if (v == null || v === false) continue;
      if (k === 'class') el.className = v;
      else if (k === 'value') value = v;
      else if (k.length > 2 && k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
      else if (v === true) el.setAttribute(k, '');
      else el.setAttribute(k, v);
    }
  }
  append(el, kids);
  if (value !== undefined) el.value = value;
  return el;
}

export const span = (cls, ...kids) => h('span', { class: cls }, ...kids);

export function btn(label, { cls = '', onclick, disabled, title, busyKey } = {}) {
  const isBusy = busyKey && UI.busy.has(busyKey);
  return h('button', {
    type: 'button',
    class: `btn ${cls}${isBusy ? ' is-busy' : ''}`,
    onclick,
    disabled: disabled || isBusy,
    title,
  }, label);
}

export function field(key, attrs = {}, def = '') {
  const { tag = 'input', ...rest } = attrs;
  const el = h(tag, { ...rest, 'data-draft': key });
  el.value = UI.drafts.has(key) ? UI.drafts.get(key) : def;
  el.addEventListener('input', () => UI.drafts.set(key, el.value));
  return el;
}

export function selectField(key, options, def = '', attrs = {}) {
  const cur = UI.drafts.has(key) ? UI.drafts.get(key) : def;
  const el = h('select', { class: 'inp', ...attrs, 'data-draft': key },
    options.map(([v, l]) => h('option', { value: v, selected: v === cur }, l)));
  el.value = cur;
  el.addEventListener('change', () => UI.drafts.set(key, el.value));
  return el;
}

export const pct = (x) => (typeof x === 'number' ? `${Math.round(x * 100)}%` : '—');

export function dur(ms) {
  const s = Math.max(0, Math.floor((ms || 0) / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m${String(s % 60).padStart(2, '0')}s`;
  const hr = Math.floor(m / 60);
  if (hr < 48) return `${hr}h${String(m % 60).padStart(2, '0')}m`;
  return `${Math.floor(hr / 24)}d`;
}

export function ago(ms) {
  if (!ms) return '—';
  const d = Math.max(0, Date.now() - ms);
  return d < 5000 ? L('刚刚', 'just now') : L(`${dur(d)}前`, `${dur(d)} ago`);
}

export function clock(ms) {
  return ms ? new Date(ms).toLocaleTimeString(localeTag(), { hour12: false }) : '';
}

export function clockHM(ms) {
  return ms ? new Date(ms).toLocaleTimeString(localeTag(), { hour12: false, hour: '2-digit', minute: '2-digit' }) : '';
}

export function fmtBytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

export function muteRemain(until) {
  if (isIndefiniteMute(until)) return L('手动开启', 'Off');
  const rem = Math.max(0, (until || 0) - Date.now());
  const mins = Math.ceil(rem / 60000);
  if (mins < 1) return '<1m';
  if (mins < 60) return `${mins}m`;
  const hr = Math.floor(mins / 60);
  const m = mins % 60;
  if (hr < 24) return m ? `${hr}h${m}m` : `${hr}h`;
  const d = Math.floor(hr / 24);
  const rh = hr % 24;
  return rh ? `${d}d${rh}h` : `${d}d`;
}

export function muteUntilLabel(ms) {
  if (!ms) return '';
  if (isIndefiniteMute(ms)) return L('手动开启前', 'until re-enabled');
  const now = new Date();
  const dt = new Date(ms);
  const sameDay = now.getFullYear() === dt.getFullYear() && now.getMonth() === dt.getMonth() && now.getDate() === dt.getDate();
  const tom = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1);
  const isTom = tom.getFullYear() === dt.getFullYear() && tom.getMonth() === dt.getMonth() && tom.getDate() === dt.getDate();
  const hm = clockHM(ms);
  if (sameDay) return L(`今天 ${hm}`, `Today ${hm}`);
  if (isTom) return L(`明天 ${hm}`, `Tomorrow ${hm}`);
  return `${dt.getMonth() + 1}/${dt.getDate()} ${hm}`;
}

export function tomorrowAt9Ms() {
  const d = new Date();
  d.setDate(d.getDate() + 1);
  d.setHours(9, 0, 0, 0);
  return d.getTime();
}

export function timeStrToUntilMs(hhmm) {
  const m = String(hhmm || '').match(/^(\d{2}):(\d{2})$/);
  if (!m) return null;
  const hh = Number(m[1]);
  const mm = Number(m[2]);
  if (hh > 23 || mm > 59) return null;
  const d = new Date();
  d.setHours(hh, mm, 0, 0);
  if (d.getTime() <= Date.now() + 30000) d.setDate(d.getDate() + 1);
  return d.getTime();
}

export function defaultMuteTimeStr() {
  const d = new Date(Date.now() + 3600000);
  d.setMinutes(0, 0, 0);
  if (d.getTime() <= Date.now() + 900000) d.setHours(d.getHours() + 1);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
}

export function shorthand(b) {
  if (!b) return L('默认', 'default');
  if (b.same_as) return L(`同 ${stageName(b.same_as)}`, `same as ${stageName(b.same_as)}`);
  let s = b.agent || 'auto';
  if (b.model) s += `:${b.model}`;
  if (b.effort) s += `@${b.effort}`;
  if (b.native) s += ` /${b.native}`;
  return s;
}

export const isFin = (v) => typeof v === 'number' && Number.isFinite(v);

export function fmtTokens(n) {
  if (!isFin(n) || n < 0) return '—';
  if (n >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(n >= 10_000_000_000 ? 1 : 2).replace(/\.?0+$/, '')}B`;
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 10_000_000 ? 1 : 2).replace(/\.0+$/, '')}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(n >= 100_000 ? 0 : 1).replace(/\.0$/, '')}K`;
  return String(Math.round(n));
}

export function cacheHitRate(inputTokens, cacheReadTokens) {
  if (!isFin(inputTokens) || inputTokens <= 0 || !isFin(cacheReadTokens) || cacheReadTokens < 0) return null;
  return Math.max(0, Math.min(100, (cacheReadTokens / inputTokens) * 100));
}

export function fmtHitRate(rate) {
  if (!isFin(rate) || rate < 0) return '—';
  if (rate === 0 || rate >= 99.95) return `${Math.round(rate)}%`;
  return `${rate.toFixed(1).replace(/\.0$/, '')}%`;
}

export function cacheHitTone(rate) {
  if (!isFin(rate) || rate < 0) return 'muted';
  if (rate >= 80) return 'good';
  if (rate >= 50) return 'mid';
  return 'low';
}

export function ctxPctOf(m) {
  if (!m) return null;
  if (isFin(m.context_used_pct)) return Math.max(0, Math.min(100, m.context_used_pct));
  if (isFin(m.context_used_tokens) && isFin(m.context_window_tokens) && m.context_window_tokens > 0) {
    return Math.max(0, Math.min(100, (m.context_used_tokens / m.context_window_tokens) * 100));
  }
  return null;
}

export function tpsOf(m) {
  if (!m || !isFin(m.tps) || m.tps <= 0) return null;
  return m.tps;
}

export function ttftOf(m) {
  if (!m || !isFin(m.ttft_ms) || m.ttft_ms <= 0) return null;
  return m.ttft_ms;
}

export function ttftTone(ms) {
  if (!isFin(ms) || ms <= 0) return 'ok';
  return ms < 3000 ? 'fast' : ms <= 12000 ? 'ok' : 'slow';
}

export function ctxTone(p) {
  if (p == null) return 'ok';
  if (p > 85) return 'high';
  if (p >= 70) return 'warn';
  return 'ok';
}

export function metricsSrcLabel(src) {
  return {
    agy_db: L('AGY 会话库 (原生)', 'AGY native DB'),
    transcript: L('对话日志 (原生)', 'Native transcript'),
    status_line: L('终端状态栏', 'Terminal status line'),
    cc_switch: L('cc-switch 代理日志', 'cc-switch proxy log'),
    none: L('暂无数据源', 'No telemetry source'),
  }[src] || src || L('未知', 'Unknown');
}

export function fmtMs(ms) {
  if (!isFin(ms) || ms < 0) return '—';
  return ms < 1000 ? `${Math.round(ms)} ms` : `${(ms / 1000).toFixed(2)}s`;
}

export function ctxBar(pctVal, small = false) {
  const tone = ctxTone(pctVal);
  const w = pctVal == null ? 0 : Math.max(0, Math.min(100, pctVal));
  return h('span', { class: `m-bar${small ? ' sm' : ''}${tone !== 'ok' ? ` m-${tone}` : ''}` }, h('i', { style: `width:${w.toFixed(1)}%` }));
}

export function sessionTotalTokens(m) {
  if (!m) return null;
  const hasIn = isFin(m.total_input_tokens);
  const hasOut = isFin(m.total_output_tokens);
  if (!hasIn && !hasOut) return null;
  const tot = (hasIn ? m.total_input_tokens : 0) + (hasOut ? m.total_output_tokens : 0);
  return Number.isFinite(tot) && tot > 0 ? tot : null;
}

const AGY_DB_WARN_BYTES = 100 * 1048576;
const AGY_DB_INLINE_BYTES = 200 * 1048576;
const AGY_DB_HIGH_BYTES = 250 * 1048576;
let telPinnedSid = '';
let telDismissBound = false;

function clearPinnedTel() {
  telPinnedSid = '';
  if (typeof document === 'undefined' || typeof document.querySelectorAll !== 'function') return;
  for (const node of document.querySelectorAll('.ws-telemetry.is-pinned')) {
    node.classList.remove('is-pinned');
    node.querySelector('.ws-tel-sum')?.setAttribute('aria-expanded', 'false');
  }
}

function bindTelDismiss() {
  if (telDismissBound || typeof document === 'undefined' || typeof document.addEventListener !== 'function') return;
  telDismissBound = true;
  document.addEventListener('pointerdown', (e) => {
    if (!telPinnedSid) return;
    if (typeof Element !== 'undefined' && e.target instanceof Element && e.target.closest('.ws-telemetry')) return;
    clearPinnedTel();
  });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && telPinnedSid) {
      e.stopPropagation();
      clearPinnedTel();
    }
  });
}

export function patchTelemetryStripEl(el, s) {
  if (!el) return el;
  bindTelDismiss();
  const sid = s?.session_id || '';
  if (el.dataset.telSid !== sid) el.dataset.telSid = sid;
  let refs = el._telRefs;
  if (!refs) {
    const emptyEl = span('ws-tel-empty ws-hidden', '');
    const isPinnedInit = Boolean(sid) && telPinnedSid === sid;
    const sumCtxEl = span('ws-tel-sum-ctx', '');
    const sumBarFillEl = h('i');
    const sumBarEl = h('span', { class: 'm-bar sm ws-hidden' }, sumBarFillEl);
    const sumTpsEl = span('ws-tel-sum-tps ws-hidden', '');
    const sumAlertEl = h('i', { class: 'ws-tel-sum-alert ws-hidden', 'aria-hidden': 'true' });
    const sumCaretEl = span('ws-tel-sum-caret', '▾');
    sumCaretEl.setAttribute('aria-hidden', 'true');
    const sumBtn = h('button', {
      type: 'button',
      class: 'ws-tel-sum ws-hidden',
      'aria-haspopup': 'dialog',
      'aria-expanded': isPinnedInit ? 'true' : 'false',
      onclick: (e) => {
        e?.stopPropagation?.();
        const curSid = el.dataset.telSid;
        if (!curSid) return;
        telPinnedSid = telPinnedSid === curSid ? '' : curSid;
        const pinned = telPinnedSid === curSid;
        el.classList.toggle('is-pinned', pinned);
        sumBtn.setAttribute('aria-expanded', pinned ? 'true' : 'false');
      },
    }, sumCtxEl, sumBarEl, sumTpsEl, sumAlertEl, sumCaretEl);

    const dbBtn = h('button', {
      type: 'button',
      class: 'ws-tel-pill ws-tel-db ws-hidden',
      onclick: () => {
        const curSid = el.dataset.telSid;
        if (curSid) APP.compactAgyDb(curSid);
      },
    });

    const popTitleEl = span('ws-tel-pop-title', '');
    const popSrcEl = span('ws-tel-pop-src ws-hidden', '');
    const popHeadEl = h('div', { class: 'ws-tel-pop-head' }, popTitleEl, popSrcEl);

    const ctxKeyEl = span('ws-tel-k ws-hidden', '');
    const ctxTextEl = document.createTextNode('');
    const ctxFillEl = h('i');
    const ctxBarEl = h('span', { class: 'm-bar ws-hidden' }, ctxFillEl);
    const ctxEl = h('span', { class: 'ws-tel-pill ws-hidden' }, ctxTextEl, ctxBarEl);
    const ctxRowV = h('div', { class: 'ws-tel-v ws-hidden' }, ctxEl);

    const tpsKeyEl = span('ws-tel-k ws-hidden', '');
    const tpsEl = span('', '');
    const tpsSubEl = span('ws-tel-sub ws-hidden', '');
    const tpsRowV = h('div', { class: 'ws-tel-v ws-hidden' }, tpsEl, tpsSubEl);

    const ttftKeyEl = span('ws-tel-k ws-hidden', '');
    const ttftEl = span('', '');
    const ttftSubEl = span('ws-tel-sub ws-hidden', '');
    const ttftRowV = h('div', { class: 'ws-tel-v ws-hidden' }, ttftEl, ttftSubEl);

    const usageKeyEl = span('ws-tel-k ws-hidden', '');
    const usageBtn = h('button', {
      type: 'button',
      class: 'ws-tel-pill ws-tel-usage',
      onclick: () => {
        clearPinnedTel();
        UI.modal = 'usage';
        APP.rerender();
      },
    });
    const usageSubEl = span('ws-tel-sub ws-hidden', '');
    const usageRowV = h('div', { class: 'ws-tel-v ws-hidden' }, usageBtn, usageSubEl);

    const dbKeyEl = span('ws-tel-k ws-hidden', '');
    const dbValEl = span('ws-tel-pop-db-val', '');
    const dbActBtn = h('button', {
      type: 'button',
      class: 'ws-tel-pop-db-act',
      onclick: () => {
        const curSid = el.dataset.telSid;
        if (curSid) APP.compactAgyDb(curSid);
      },
    });
    const dbRowV = h('div', { class: 'ws-tel-v ws-tel-pop-db ws-hidden' }, dbValEl, dbActBtn);

    const popGridEl = h('div', { class: 'ws-tel-grid' },
      ctxKeyEl, ctxRowV,
      tpsKeyEl, tpsRowV,
      ttftKeyEl, ttftRowV,
      usageKeyEl, usageRowV,
      dbKeyEl, dbRowV,
    );

    const popMoreBtn = h('button', {
      type: 'button',
      class: 'ws-tel-pop-more',
      onclick: () => {
        const curSid = el.dataset.telSid;
        clearPinnedTel();
        if (curSid) APP.openDrawer('session', { sessionId: curSid });
      },
    });
    const popFootEl = h('div', { class: 'ws-tel-pop-foot' }, popMoreBtn);

    const popEl = h('div', {
      class: 'ws-tel-pop ws-hidden',
      role: 'dialog',
      'aria-label': L('会话遥测', 'Session telemetry'),
    }, popHeadEl, popGridEl, popFootEl);

    if (isPinnedInit) el.classList.add('is-pinned');
    refs = {
      emptyEl,
      sumBtn,
      sumCtxEl,
      sumBarEl,
      sumBarFillEl,
      sumTpsEl,
      sumAlertEl,
      sumCaretEl,
      dbBtn,
      popEl,
      popTitleEl,
      popSrcEl,
      ctxKeyEl,
      ctxRowV,
      ctxEl,
      ctxTextEl,
      ctxBarEl,
      ctxFillEl,
      tpsKeyEl,
      tpsRowV,
      tpsEl,
      tpsSubEl,
      ttftKeyEl,
      ttftRowV,
      ttftEl,
      ttftSubEl,
      usageKeyEl,
      usageRowV,
      usageBtn,
      usageSubEl,
      dbKeyEl,
      dbRowV,
      dbValEl,
      dbActBtn,
      popMoreBtn,
    };
    el._telRefs = refs;
    el.replaceChildren(emptyEl, sumBtn, dbBtn, popEl);
  }

  const isPinnedNow = Boolean(sid) && telPinnedSid === sid;
  if (el.classList.contains('is-pinned') !== isPinnedNow) el.classList.toggle('is-pinned', isPinnedNow);
  const wantExp = isPinnedNow ? 'true' : 'false';
  if (refs.sumBtn.getAttribute('aria-expanded') !== wantExp) refs.sumBtn.setAttribute('aria-expanded', wantExp);

  const m = s?.metrics;
  const pctVal = ctxPctOf(m);
  const tpsVal = tpsOf(m);
  const ttftVal = ttftOf(m);
  const totVal = sessionTotalTokens(m);
  const isAgyNative = s?.agent === 'agy' && !s?.custom_agent;
  const dbBytes = isAgyNative ? (S.agyDbSizes?.get(sid) || 0) : 0;
  const isWorking = s?.state === 'working';
  const isArmed = Boolean(S.autoCompactAgyOnIdle?.has?.(sid));
  const busyCompact = UI.busy.has(`compact-db:${sid}`);
  const showDbInPop = isAgyNative && dbBytes > 0;
  const showDbInline = showDbInPop && (dbBytes >= AGY_DB_INLINE_BYTES || (isWorking && isArmed) || busyCompact);
  const tone = ctxTone(pctVal);
  const tTone = ttftTone(ttftVal);
  const hasUsed = isFin(m?.context_used_tokens);
  const hasWin = isFin(m?.context_window_tokens) && m.context_window_tokens > 0;
  const hasCtx = pctVal != null || hasUsed;
  const isEmpty = !hasCtx && tpsVal == null && ttftVal == null && totVal == null && !showDbInPop;

  refs.emptyEl.classList.toggle('ws-hidden', !isEmpty);
  if (isEmpty) {
    const emptyTxt = L('遥测待采集', 'Telemetry pending');
    if (refs.emptyEl.textContent !== emptyTxt) refs.emptyEl.textContent = emptyTxt;
    refs.sumBtn.classList.add('ws-hidden');
    refs.dbBtn.classList.add('ws-hidden');
    refs.popEl.classList.add('ws-hidden');
    return el;
  }

  refs.sumBtn.classList.remove('ws-hidden');
  refs.popEl.classList.remove('ws-hidden');

  const wantPopTitle = L('会话遥测', 'Session telemetry');
  if (refs.popTitleEl.textContent !== wantPopTitle) refs.popTitleEl.textContent = wantPopTitle;
  if (refs.popEl.getAttribute('aria-label') !== wantPopTitle) refs.popEl.setAttribute('aria-label', wantPopTitle);
  const srcTxt = m?.source && m.source !== 'none' ? metricsSrcLabel(m.source) : '';
  refs.popSrcEl.classList.toggle('ws-hidden', !srcTxt);
  if (srcTxt && refs.popSrcEl.textContent !== srcTxt) refs.popSrcEl.textContent = srcTxt;
  const wantMoreTxt = L('打开会话详情 →', 'Open session details →');
  if (refs.popMoreBtn.textContent !== wantMoreTxt) refs.popMoreBtn.textContent = wantMoreTxt;

  // Summary pill
  const sumCtxTxt = pctVal != null
    ? `${Math.round(pctVal)}%`
    : (hasUsed ? fmtTokens(m.context_used_tokens) : L('遥测', 'Metrics'));
  const sumCtxTone = pctVal != null || hasUsed ? (tone === 'high' ? ' ws-tel-high' : tone === 'warn' ? ' ws-tel-warn' : '') : '';
  const wantSumCtxCls = `ws-tel-sum-ctx${sumCtxTone}`;
  if (refs.sumCtxEl.className !== wantSumCtxCls) refs.sumCtxEl.className = wantSumCtxCls;
  if (refs.sumCtxEl.textContent !== sumCtxTxt) refs.sumCtxEl.textContent = sumCtxTxt;

  if (pctVal != null) {
    const wantSumBarCls = `m-bar sm${tone !== 'ok' ? ` m-${tone}` : ''}`;
    if (refs.sumBarEl.className !== wantSumBarCls) refs.sumBarEl.className = wantSumBarCls;
    const w = `${Math.max(0, Math.min(100, pctVal)).toFixed(1)}%`;
    if (refs.sumBarFillEl.style.width !== w) refs.sumBarFillEl.style.width = w;
  } else {
    refs.sumBarEl.classList.add('ws-hidden');
  }

  if (tpsVal != null) {
    refs.sumTpsEl.classList.remove('ws-hidden');
    const wantSumTps = `${tpsVal.toFixed(1)} tok/s`;
    if (refs.sumTpsEl.textContent !== wantSumTps) refs.sumTpsEl.textContent = wantSumTps;
  } else {
    refs.sumTpsEl.classList.add('ws-hidden');
  }

  const dbNeedsAttention = dbBytes >= AGY_DB_WARN_BYTES && dbBytes < AGY_DB_INLINE_BYTES;
  const hasAlert = tTone === 'slow' || dbNeedsAttention;
  refs.sumAlertEl.classList.toggle('ws-hidden', !hasAlert);

  const ariaParts = [];
  if (pctVal != null) ariaParts.push(L(`上下文 ${Math.round(pctVal)}%`, `context ${Math.round(pctVal)}%`));
  else if (hasUsed) ariaParts.push(L(`上下文 ${fmtTokens(m.context_used_tokens)}`, `context ${fmtTokens(m.context_used_tokens)}`));
  if (tpsVal != null) ariaParts.push(`${tpsVal.toFixed(1)} tok/s`);
  if (ttftVal != null) ariaParts.push(L(`首字 ${fmtMs(ttftVal)}`, `TTFT ${fmtMs(ttftVal)}`));
  if (hasAlert) ariaParts.push(L('有待关注项', 'attention needed'));
  const wantAria = ariaParts.length
    ? L(`会话遥测：${ariaParts.join(' · ')}`, `Session telemetry: ${ariaParts.join(' · ')}`)
    : L('会话遥测', 'Session telemetry');
  if (refs.sumBtn.getAttribute('aria-label') !== wantAria) refs.sumBtn.setAttribute('aria-label', wantAria);

  // Popover row: Context
  if (hasCtx) {
    const wantK = L('上下文', 'Context');
    if (refs.ctxKeyEl.textContent !== wantK) refs.ctxKeyEl.textContent = wantK;
    refs.ctxKeyEl.classList.remove('ws-hidden');
    refs.ctxRowV.classList.remove('ws-hidden');
    let ctxText = '';
    if (hasUsed && hasWin && pctVal != null) ctxText = `${fmtTokens(m.context_used_tokens)} / ${fmtTokens(m.context_window_tokens)} · ${Math.round(pctVal)}%`;
    else if (pctVal != null) ctxText = `${Math.round(pctVal)}%`;
    else if (hasUsed) ctxText = fmtTokens(m.context_used_tokens);
    const ctxTipParts = [];
    if (m?.source && m.source !== 'none') ctxTipParts.push(`${L('来源：', 'Source: ')}${metricsSrcLabel(m.source)}`);
    if (isFin(m?.total_input_tokens) || isFin(m?.total_output_tokens)) {
      ctxTipParts.push(L(`累计输入 ${fmtTokens(m?.total_input_tokens)} · 输出 ${fmtTokens(m?.total_output_tokens)}`, `Total in ${fmtTokens(m?.total_input_tokens)} · out ${fmtTokens(m?.total_output_tokens)}`));
    }
    const ctxCls = tone === 'high' ? ' ws-tel-high' : tone === 'warn' ? ' ws-tel-warn' : '';
    const wantCtxClass = `ws-tel-pill${ctxCls}`;
    if (refs.ctxEl.className !== wantCtxClass) refs.ctxEl.className = wantCtxClass;
    const wantCtxTitle = ctxTipParts.join(' | ') || L('上下文容量', 'Context window');
    if (refs.ctxEl.title !== wantCtxTitle) refs.ctxEl.title = wantCtxTitle;
    if (refs.ctxTextEl.nodeValue !== ctxText) refs.ctxTextEl.nodeValue = ctxText;
    if (pctVal != null) {
      const wantBarCls = `m-bar${tone !== 'ok' ? ` m-${tone}` : ''}`;
      if (refs.ctxBarEl.className !== wantBarCls) refs.ctxBarEl.className = wantBarCls;
      const w = `${Math.max(0, Math.min(100, pctVal)).toFixed(1)}%`;
      if (refs.ctxFillEl.style.width !== w) refs.ctxFillEl.style.width = w;
    } else {
      refs.ctxBarEl.classList.add('ws-hidden');
    }
  } else {
    refs.ctxKeyEl.classList.add('ws-hidden');
    refs.ctxRowV.classList.add('ws-hidden');
  }

  // Popover row: Speed
  if (tpsVal != null) {
    const wantK = L('速度', 'Speed');
    if (refs.tpsKeyEl.textContent !== wantK) refs.tpsKeyEl.textContent = wantK;
    refs.tpsKeyEl.classList.remove('ws-hidden');
    refs.tpsRowV.classList.remove('ws-hidden');
    const wantTpsText = `${tpsVal.toFixed(1)} tok/s`;
    if (refs.tpsEl.textContent !== wantTpsText) refs.tpsEl.textContent = wantTpsText;
    const tpsSub = (isFin(m?.last_output_tokens) && isFin(m?.last_duration_ms))
      ? L(`样本（含思考）${fmtTokens(m.last_output_tokens)} tok / ${fmtMs(m.last_duration_ms)}`, `Sample (incl. thinking) ${fmtTokens(m.last_output_tokens)} tok / ${fmtMs(m.last_duration_ms)}`)
      : '';
    refs.tpsSubEl.classList.toggle('ws-hidden', !tpsSub);
    if (tpsSub && refs.tpsSubEl.textContent !== tpsSub) refs.tpsSubEl.textContent = tpsSub;
    const tpsTipParts = [];
    if (tpsSub) tpsTipParts.push(tpsSub);
    if (ttftVal != null) tpsTipParts.push(L(`最近首字 TTFT：${fmtMs(ttftVal)}`, `Latest TTFT: ${fmtMs(ttftVal)}`));
    if (m?.source && m.source !== 'none') tpsTipParts.push(`${L('来源：', 'Source: ')}${metricsSrcLabel(m.source)}`);
    const wantTpsTitle = tpsTipParts.join(' | ') || L('输出速度', 'Output speed');
    if (refs.tpsEl.title !== wantTpsTitle) refs.tpsEl.title = wantTpsTitle;
  } else {
    refs.tpsKeyEl.classList.add('ws-hidden');
    refs.tpsRowV.classList.add('ws-hidden');
  }

  // Popover row: TTFT
  if (ttftVal != null) {
    const wantK = L('首字', 'TTFT');
    if (refs.ttftKeyEl.textContent !== wantK) refs.ttftKeyEl.textContent = wantK;
    refs.ttftKeyEl.classList.remove('ws-hidden');
    refs.ttftRowV.classList.remove('ws-hidden');
    const turnCnt = (Array.isArray(m?.recent_turns) && m.recent_turns.length)
      ? m.recent_turns.length
      : (isFin(m?.recent_turn_count) ? m.recent_turn_count : 0);
    const ttftSubParts = [];
    if (isFin(m?.avg_ttft_ms) && m.avg_ttft_ms > 0) {
      ttftSubParts.push(L(`平均 ${fmtMs(m.avg_ttft_ms)}`, `Avg ${fmtMs(m.avg_ttft_ms)}`));
    }
    ttftSubParts.push(L(`已记录 ${turnCnt} 回合`, `${turnCnt} turns recorded`));
    const ttftSub = ttftSubParts.join(' · ');
    refs.ttftSubEl.classList.remove('ws-hidden');
    if (refs.ttftSubEl.textContent !== ttftSub) refs.ttftSubEl.textContent = ttftSub;
    const wantTtftCls = tTone === 'fast' ? 'ttft-fast' : tTone === 'slow' ? 'ttft-slow' : '';
    if (refs.ttftEl.className !== wantTtftCls) refs.ttftEl.className = wantTtftCls;
    const wantTtftText = fmtMs(ttftVal);
    if (refs.ttftEl.textContent !== wantTtftText) refs.ttftEl.textContent = wantTtftText;
    const ttftTipParts = [
      L(`最近首字延迟：${fmtMs(ttftVal)}`, `Latest TTFT: ${fmtMs(ttftVal)}`),
      ...(isFin(m?.avg_ttft_ms) && m.avg_ttft_ms > 0 ? [L(`平均首字延迟：${fmtMs(m.avg_ttft_ms)}`, `Average TTFT: ${fmtMs(m.avg_ttft_ms)}`)] : []),
      L(`已记录回合：${turnCnt}`, `Recorded turns: ${turnCnt}`),
      ...(m?.source && m.source !== 'none' ? [`${L('来源：', 'Source: ')}${metricsSrcLabel(m.source)}`] : []),
    ];
    const wantTtftTitle = ttftTipParts.join(' | ') || L('首字延迟', 'Time to first token');
    if (refs.ttftEl.title !== wantTtftTitle) refs.ttftEl.title = wantTtftTitle;
  } else {
    refs.ttftKeyEl.classList.add('ws-hidden');
    refs.ttftRowV.classList.add('ws-hidden');
  }

  // Popover row: Total usage
  if (totVal != null) {
    const wantK = L('累计', 'Total');
    if (refs.usageKeyEl.textContent !== wantK) refs.usageKeyEl.textContent = wantK;
    refs.usageKeyEl.classList.remove('ws-hidden');
    refs.usageRowV.classList.remove('ws-hidden');
    const totHit = isFin(m?.total_cache_read_tokens) && m.total_cache_read_tokens > 0
      ? cacheHitRate(m?.total_input_tokens, m.total_cache_read_tokens)
      : null;
    const usageSubParts = [
      L(`输入 ${fmtTokens(m?.total_input_tokens || 0)} · 输出 ${fmtTokens(m?.total_output_tokens || 0)}`, `In ${fmtTokens(m?.total_input_tokens || 0)} · Out ${fmtTokens(m?.total_output_tokens || 0)}`),
      ...(isFin(m?.total_cache_read_tokens) && m.total_cache_read_tokens > 0
        ? [L(
          `缓存命中 ${fmtTokens(m.total_cache_read_tokens)}${totHit != null ? `（命中率 ${fmtHitRate(totHit)}）` : ''}`,
          `Cache read ${fmtTokens(m.total_cache_read_tokens)}${totHit != null ? ` (${fmtHitRate(totHit)} hit)` : ''}`,
        )]
        : []),
    ];
    const usageSub = usageSubParts.join(' · ');
    refs.usageSubEl.classList.remove('ws-hidden');
    if (refs.usageSubEl.textContent !== usageSub) refs.usageSubEl.textContent = usageSub;
    const usageTipParts = [
      L(`会话总消耗：${fmtTokens(totVal)} tokens`, `Session total: ${fmtTokens(totVal)} tokens`),
      ...usageSubParts,
      L('点击查看每日 Token 用量统计', 'Click to view daily token usage dashboard'),
    ];
    const wantUsageTitle = usageTipParts.join(' | ');
    if (refs.usageBtn.title !== wantUsageTitle) refs.usageBtn.title = wantUsageTitle;
    const wantUsageText = `${fmtTokens(totVal)} tokens ›`;
    if (refs.usageBtn.textContent !== wantUsageText) refs.usageBtn.textContent = wantUsageText;
  } else {
    refs.usageKeyEl.classList.add('ws-hidden');
    refs.usageRowV.classList.add('ws-hidden');
  }

  // Inline DB anomaly pill + Popover DB row
  if (showDbInPop) {
    const mb = (dbBytes / (1024 * 1024)).toFixed(0);
    const isHigh = dbBytes >= AGY_DB_HIGH_BYTES;
    const isWarn = dbBytes >= AGY_DB_WARN_BYTES && !isHigh;
    const wantDbTip = isWorking && isArmed
      ? L(
        '已预约：本轮对话空闲后将自动短暂休眠 → 压缩释放碎片与进程内存 → 原位恢复（点击取消预约）',
        'Scheduled: once this turn becomes idle, will briefly suspend → compact SQLite & free RAM → resume in-place (click to cancel).',
      )
      : isWorking
        ? L(
          'AGY 会话数据库较大；点击预约在本轮对话结束后自动压缩释放碎片与内存（也可点『接力新开』彻底开启轻量新会话）',
          'Large AGY conversation DB; click to schedule auto-compact once this turn finishes (or use Rollover for a fresh lightweight session).',
        )
        : L(
          '点击自动短暂休眠 → 压缩 SQLite 碎片与释放进程内存 → 原位恢复会话',
          'Click to briefly suspend → compact SQLite fragmentation & free RAM → resume in-place',
        );

    const wantK = L('会话库', 'DB');
    if (refs.dbKeyEl.textContent !== wantK) refs.dbKeyEl.textContent = wantK;
    refs.dbKeyEl.classList.remove('ws-hidden');
    const wantPopDbCls = `ws-tel-v ws-tel-pop-db${isHigh ? ' is-high' : isWarn ? ' is-warn' : ''}`;
    if (refs.dbRowV.className !== wantPopDbCls) refs.dbRowV.className = wantPopDbCls;
    const wantPopDbVal = `${mb} MB`;
    if (refs.dbValEl.textContent !== wantPopDbVal) refs.dbValEl.textContent = wantPopDbVal;
    refs.dbActBtn.disabled = busyCompact;
    const wantActTxt = busyCompact
      ? L('压缩中…', 'Compacting…')
      : (isWorking && isArmed
        ? L('取消预约', 'Cancel')
        : (isWorking ? L('预约压缩', 'Schedule') : L('立即压缩', 'Compact')));
    if (refs.dbActBtn.textContent !== wantActTxt) refs.dbActBtn.textContent = wantActTxt;
    if (refs.dbActBtn.title !== wantDbTip) refs.dbActBtn.title = wantDbTip;

    if (showDbInline) {
      const wantDbCls = `ws-tel-pill ws-tel-db${isHigh ? ' is-high' : ''}${isWorking && isArmed ? ' is-armed' : ''}`;
      if (refs.dbBtn.className !== wantDbCls) refs.dbBtn.className = wantDbCls;
      refs.dbBtn.disabled = busyCompact;
      const wantDbTxt = busyCompact
        ? L('压缩中…', 'Compacting…')
        : (isWorking && isArmed ? L(`DB ${mb} MB · 待压`, `DB ${mb} MB · Armed`) : `DB ${mb} MB`);
      if (refs.dbBtn.textContent !== wantDbTxt) refs.dbBtn.textContent = wantDbTxt;
      if (refs.dbBtn.title !== wantDbTip) refs.dbBtn.title = wantDbTip;
    } else {
      refs.dbBtn.classList.add('ws-hidden');
    }
  } else {
    refs.dbKeyEl.classList.add('ws-hidden');
    refs.dbRowV.classList.add('ws-hidden');
    refs.dbBtn.classList.add('ws-hidden');
  }
  return el;
}

export function buildTelemetryStrip(s) {
  const el = h('div', { class: 'ws-telemetry', 'data-tel-sid': s?.session_id || '' });
  return patchTelemetryStripEl(el, s);
}

export function errText(e) {
  if (e && typeof e === 'object' && 'code' in e && e.code && e.code !== 'unavailable') {
    return L(`${e.message}（${e.code}）`, `${e.message} (${e.code})`);
  }
  return e?.message || String(e);
}

export function deliveryText(r) {
  if (!r) return L('已发送', 'Sent');
  const lvl = levelLabel(r.level);
  const ack = r.ack === 'unverified_legacy' ? L(' · 存量会话已写入', ' · written to legacy session') : '';
  return `${lvl} · ${stateText(r.status)}${r.pane ? ` · ${r.pane}` : ''}${ack}`;
}

export function warnText(w) {
  switch (w.warning) {
    case 'same_model_reviewer': return L(`Reviewer 与实现者使用同一模型（${w.model}），存在自审偏差风险`, `Reviewer uses the same model (${w.model}) as implementer — self-review bias risk`);
    case 'native_agent_mismatch': return L(`${stageName(w.stage)}：原生模式 ${w.native} 与 agent ${w.agent} 不匹配`, `${stageName(w.stage)}: native mode ${w.native} does not match agent ${w.agent}`);
    case 'unknown_model': return L(`${stageName(w.stage)}：${w.agent} 未知模型 “${w.model}”`, `${stageName(w.stage)}: unknown model "${w.model}" for ${w.agent}`);
    case 'stage_not_in_playbook': return L(`阶段 ${stageName(w.stage)} 不属于 ${w.playbook}，已忽略`, `Stage ${stageName(w.stage)} is not part of ${w.playbook}; ignored`);
    case 'unrecognized': return L(`未识别片段：“${w.text}”`, `Unrecognized clause: "${w.text}"`);
    default: return JSON.stringify(w);
  }
}

function promoteToastPopover(box) {
  if (!box || !box.isConnected || typeof box.showPopover !== 'function') return;
  try {
    if (box.matches(':popover-open')) box.hidePopover();
    box.showPopover();
  } catch (err) {
    console.debug('toast showPopover skipped:', err);
  }
}

export function toast(msg, kind = 'ok', opts = {}) {
  const box = $('#toasts');
  if (!box) return;
  const dotCls = kind === 'err' ? 'dot-error' : kind === 'warn' ? 'dot-needs_permission' : 'dot-done';
  let el = null;
  const dismiss = () => {
    el?.remove();
    if (box.children.length === 0 && box.isConnected && typeof box.hidePopover === 'function') {
      try {
        if (box.matches(':popover-open')) box.hidePopover();
      } catch (err) {
        console.debug('toast hidePopover skipped:', err);
      }
    }
  };
  const actBtn = opts?.actionLabel && typeof opts?.onAction === 'function'
    ? h('button', {
      type: 'button',
      class: 'btn xs toast-act',
      onclick: () => {
        dismiss();
        opts.onAction();
      },
    }, opts.actionLabel)
    : null;
  el = h('div', { class: 'toast' }, h('i', { class: `dot ${dotCls}` }), h('span', null, msg), actBtn);
  box.appendChild(el);
  while (box.children.length > 4) box.firstChild.remove();
  promoteToastPopover(box);
  const ttlMs = Number.isFinite(opts?.durationMs) && opts.durationMs > 0
    ? opts.durationMs
    : (kind === 'err' ? TOAST_MS * 2 : TOAST_MS);
  setTimeout(dismiss, ttlMs);
}

export const statusInd = (state, text, soft = false) => span(
  `status-ind${soft ? ' pill-soft' : ''}`,
  h('i', { class: `dot dot-${state}` }),
  text || stateText(state),
);
export const agentTag = (a) => {
  const id = typeof a === 'object' && a ? sessionAgentId(a) : String(a || '');
  const isBuiltin = AGENTS.includes(id) || id === 'shell';
  const cls = isBuiltin ? id : (id ? 'custom' : 'x');
  const spec = !isBuiltin && id ? customAgentSpec(id) : null;
  return span(`tag a-${cls}`, spec?.display_name || id || '?');
};
export const modelTag = (m) => (m ? span('tag mono', m) : null);
export const bar = (x, cls = '') => h('span', { class: `bar ${cls}` }, h('i', { style: `width:${Math.max(0, Math.min(1, x || 0)) * 100}%` }));

export function skeleton(lines = 4) {
  const widths = ['w-60', 'w-80', 'w-80', 'w-40'];
  return h('div', { class: 'skel-wrap', 'aria-busy': 'true' },
    Array.from({ length: lines }, (_, i) => h('div', { class: `skel ${widths[i % widths.length]}` })));
}

export function emptyState(title, desc, action) {
  return h('div', { class: 'empty-state' }, h('h3', null, title), desc ? h('p', null, desc) : null, action || null);
}

export function errorBanner(msg, retryLabel, onRetry) {
  return h('div', { class: 'callout err' }, h('span', null, msg), onRetry ? btn(retryLabel || L('重试', 'Retry'), { cls: 'sm', onclick: onRetry }) : null);
}

export const kvRow = (k, v) => (v == null || v === '' || (Array.isArray(v) && !v.length) ? null : [h('div', { class: 'kv-k' }, k), h('div', { class: 'kv-v' }, v)]);
export function kvGrid(pairs) {
  const kids = pairs.flatMap(([k, v]) => kvRow(k, v) || []);
  return kids.length ? h('div', { class: 'kv-grid' }, kids) : null;
}

export const codeRefList = (l) => (l && l.length ? h('ul', { class: 'ref-list' }, l.map((c) => h('li', null, h('code', null, `${c.file}:${c.line}`), c.note ? span('muted', ` — ${c.note}`) : null))) : null);
export const plainList = (l) => (l && l.length ? h('ul', { class: 'prose' }, l.map((x) => h('li', null, typeof x === 'string' ? x : x.title || JSON.stringify(x)))) : null);

export function evBlock(e) {
  const isLog = e.type === 'log';
  const loc = isLog ? `${e.path}${e.line ? `:${e.line}` : ''}` : `${e.file}:${e.line_start}${e.line_end && e.line_end !== e.line_start ? `-${e.line_end}` : ''}`;
  return h('div', { class: 'stack-xs' }, h('div', { class: 'row' }, span('tag', isLog ? 'log' : 'code'), h('code', null, loc)), h('pre', { class: 'code-block' }, e.quote || ''));
}

export const evBlocks = (l) => (l && l.length ? h('div', { class: 'stack-sm' }, l.map((e) => evBlock(e.type ? e : { ...e, type: 'code' }))) : null);

function fallbackCopy(text, done) {
  const ta = h('textarea', { readonly: true, style: 'position:fixed;top:-9999px;left:-9999px;opacity:0' });
  ta.value = text;
  document.body.appendChild(ta);
  ta.focus();
  ta.select();
  try { ta.setSelectionRange(0, text.length); } catch { /* ignore */ }
  try {
    if (document.execCommand('copy')) done();
    else toast(L('复制失败，请手动选择复制', 'Copy failed — please copy manually'), 'warn');
  } catch {
    toast(L('复制失败，请手动选择复制', 'Copy failed — please copy manually'), 'warn');
  }
  ta.remove();
}

export function copyText(text, btnEl) {
  const done = () => {
    if (!btnEl) return;
    const orig = btnEl.textContent;
    btnEl.textContent = L('已复制 ✓', 'Copied ✓');
    setTimeout(() => { btnEl.textContent = orig; }, 1600);
  };
  if (window.isSecureContext && navigator.clipboard?.writeText) {
    navigator.clipboard.writeText(text).then(done).catch(() => fallbackCopy(text, done));
  } else {
    fallbackCopy(text, done);
  }
}

let recTimer = 0;

function formatScheduledBadgeText(deadlineMs, attempt, maxRetries) {
  const rem = Math.max(0, Math.ceil((deadlineMs - Date.now()) / 1000));
  const nextTry = Math.min(maxRetries || 1, (attempt || 0) + 1);
  return L(
    `⏳ 将在 ${rem}s 后自动继续 (${nextTry}/${maxRetries || 1})`,
    `⏳ Auto-continue in ${rem}s (${nextTry}/${maxRetries || 1})`,
  );
}

function tickRecoveryCountdowns() {
  const nodes = document.querySelectorAll('.recovery-countdown[data-rec-deadline]');
  if (!nodes.length) {
    if (recTimer) {
      clearInterval(recTimer);
      recTimer = 0;
    }
    return;
  }
  for (const el of nodes) {
    const dl = Number(el.dataset.recDeadline || 0);
    const att = Number(el.dataset.recAttempt || 0);
    const maxR = Number(el.dataset.recMax || 1);
    el.textContent = formatScheduledBadgeText(dl, att, maxR);
  }
}

export function recoveryStatusRow(rec) {
  if (!rec || !rec.status) return null;
  const att = Number(rec.attempt || 0);
  const maxR = Number(rec.max_retries || 0);
  let cls = 'recovery-badge';
  let badgeEl;

  if (rec.status === 'scheduled') {
    const dl = Number(rec.next_retry_ms || 0);
    cls += ' is-scheduled';
    badgeEl = h('span', {
      class: `${cls} recovery-countdown`,
      'data-rec-deadline': String(dl),
      'data-rec-attempt': String(att),
      'data-rec-max': String(maxR || 1),
    }, formatScheduledBadgeText(dl, att, maxR || 1));
    if (!recTimer) {
      recTimer = setInterval(tickRecoveryCountdowns, 1000);
    }
  } else if (rec.status === 'retrying') {
    cls += ' is-retrying';
    badgeEl = h('span', { class: cls }, L(`🔄 正在自动继续 (${att}/${maxR || att || 1})…`, `🔄 Sending continue (${att}/${maxR || att || 1})…`));
  } else if (rec.status === 'circuit_open') {
    cls += ' is-circuit';
    badgeEl = h('span', { class: cls }, L(`🛑 自动重试已熔断 (${att}/${maxR || att})`, `🛑 Retry circuit open (${att}/${maxR || att})`));
  } else if (rec.status === 'manual_only') {
    cls += ' is-manual';
    badgeEl = h('span', { class: cls }, L('⚠ 需人工处理', '⚠ Manual intervention'));
  } else {
    cls += ' is-cancelled';
    badgeEl = h('span', { class: cls }, L('已取消自动重试', 'Auto-retry cancelled'));
  }

  return h('div', { class: 'recovery-status-row' },
    badgeEl,
    rec.detail ? span('muted recovery-detail', rec.detail) : null);
}
