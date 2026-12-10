// starfane web console — cross-host session transcript full-text search (sidebar mode + Cmd/Ctrl+K)
import { agentTag, ago, btn, errText, h, span } from './dom.js';
import { searchSessionsApi } from './api.js';
import { L, getLang } from './i18n.js';
import {
  APP,
  S,
  UI,
  draft,
  hostDisplayName,
  isRemoteHost,
  sessionLabel,
} from './store.js';

const SEARCH_DEBOUNCE_MS = 220;

const FT = {
  mode: 'name', // 'name' | 'fulltext'
  status: 'idle', // 'idle' | 'loading' | 'ok' | 'err'
  activeKey: '',
  requestedKey: '',
  reqSeq: 0,
  timer: 0,
  data: null,
  err: '',
  renderSig: '',
  shortcutsBound: false,
};

function currentFilterKey(rawQuery) {
  const q = String(rawQuery || '').trim();
  if (!q) return '';
  return `${q}\n${UI.agentFilter || ''}\n${UI.showEnded ? 1 : 0}`;
}

export function getSidebarSearchMode() {
  return FT.mode;
}

export function setSidebarSearchMode(nextMode, { focus = false, select = false, immediate = false } = {}) {
  const clean = nextMode === 'fulltext' ? 'fulltext' : 'name';
  const changed = FT.mode !== clean;
  FT.mode = clean;
  FT.renderSig = '';
  if (clean === 'fulltext') {
    const q = draft('ws:filter').trim();
    if (q) {
      triggerFullTextSearch(q, { immediate });
    }
  } else {
    clearTimeout(FT.timer);
  }
  const inp = UI.wsShell?.sideSearch;
  if (inp) {
    syncSearchModeUi(UI.wsShell);
    if (focus) {
      requestAnimationFrame(() => {
        inp.focus({ preventScroll: true });
        if (select) inp.select();
      });
    }
  }
  if (changed || clean === 'fulltext') {
    APP.schedule();
  }
}

export function createSearchModeToggle() {
  const nameBtn = h('button', {
    type: 'button',
    class: 'ws-ssearch-mode-btn on',
    'data-search-mode': 'name',
    title: L('按主机、会话名称或工作目录过滤', 'Filter by host, session name, or directory'),
    onclick: () => setSidebarSearchMode('name', { focus: true }),
  }, L('名称', 'Name'));
  const ftBtn = h('button', {
    type: 'button',
    class: 'ws-ssearch-mode-btn',
    'data-search-mode': 'fulltext',
    title: L('跨主机搜索全部会话聊天正文（快捷键 ⌘K / Ctrl+K）', 'Full-text search across all hosts (⌘K / Ctrl+K)'),
    onclick: () => setSidebarSearchMode('fulltext', { focus: true, immediate: true }),
  }, L('全文', 'Full'));
  const root = h('div', {
    class: 'ws-ssearch-mode-seg',
    role: 'tablist',
    'aria-label': L('会话搜索模式', 'Session search mode'),
  }, nameBtn, ftBtn);
  root._nameBtn = nameBtn;
  root._ftBtn = ftBtn;
  return root;
}

export function syncSearchModeUi(W) {
  if (!W?.searchModeToggle || !W.sideSearch) return;
  const isFt = FT.mode === 'fulltext';
  const lang = getLang();
  const sig = `${isFt ? 'ft' : 'nm'}:${lang}`;
  if (W.searchModeToggle._sig === sig) return;
  W.searchModeToggle._sig = sig;

  const { _nameBtn: nameBtn, _ftBtn: ftBtn } = W.searchModeToggle;
  nameBtn.classList.toggle('on', !isFt);
  nameBtn.setAttribute('aria-selected', !isFt ? 'true' : 'false');
  nameBtn.textContent = L('名称', 'Name');
  nameBtn.title = L('按主机、会话名称或工作目录过滤', 'Filter by host, session name, or directory');

  ftBtn.classList.toggle('on', isFt);
  ftBtn.setAttribute('aria-selected', isFt ? 'true' : 'false');
  ftBtn.textContent = L('全文', 'Full');
  ftBtn.title = L('跨主机搜索全部会话聊天正文（快捷键 ⌘K / Ctrl+K）', 'Full-text search across all hosts (⌘K / Ctrl+K)');

  W.sideSearch.placeholder = isFt
    ? L('全文搜索聊天… (Esc 返回)', 'Search transcripts… (Esc)')
    : L('搜索会话 / 目录… (⌘K)', 'Search sessions… (⌘K)');
  W.sideSearch.title = isFt
    ? L('搜索所有会话聊天正文（⌘K / Esc 返回名称过滤）', 'Search all session transcripts (⌘K / Esc to return)')
    : L('搜索主机、会话、窗口或工作目录（⌘K 切换全文搜索）', 'Search host, session, window, or directory (⌘K full-text)');
}

export function triggerFullTextSearch(rawQuery, { immediate = false } = {}) {
  clearTimeout(FT.timer);
  const q = String(rawQuery ?? draft('ws:filter')).trim();
  if (!q) {
    FT.status = 'idle';
    FT.requestedKey = '';
    FT.activeKey = '';
    FT.data = null;
    FT.err = '';
    FT.renderSig = '';
    APP.schedule();
    return;
  }
  const key = currentFilterKey(q);
  if (!immediate && FT.status === 'ok' && FT.activeKey === key) {
    return;
  }
  FT.requestedKey = key;
  const run = async () => {
    const seq = ++FT.reqSeq;
    FT.status = 'loading';
    FT.err = '';
    FT.renderSig = '';
    APP.schedule();
    try {
      const data = await searchSessionsApi({
        q,
        agent: UI.agentFilter || '',
        includeEnded: Boolean(UI.showEnded),
        limit: 40,
      });
      if (seq !== FT.reqSeq) return;
      FT.data = data || { query: q, keywords: [], total_hits: 0, hits: [] };
      FT.activeKey = key;
      FT.status = 'ok';
      FT.err = '';
    } catch (e) {
      if (seq !== FT.reqSeq) return;
      FT.status = 'err';
      FT.err = errText(e);
    }
    FT.renderSig = '';
    APP.schedule();
  };
  if (immediate) {
    run();
  } else {
    FT.status = 'loading';
    FT.renderSig = '';
    FT.timer = setTimeout(run, SEARCH_DEBOUNCE_MS);
  }
}

export function onSidebarSearchInput() {
  if (FT.mode === 'fulltext') {
    triggerFullTextSearch(draft('ws:filter'), { immediate: false });
  }
  APP.schedule();
}

export function onSidebarSearchKeydown(e, W) {
  if (e.isComposing || e.keyCode === 229) return;
  if (e.key === 'Escape') {
    const cur = W?.sideSearch?.value || '';
    if (cur) {
      e.preventDefault();
      e.stopPropagation();
      W.sideSearch.value = '';
      UI.drafts.set('ws:filter', '');
      if (FT.mode === 'fulltext') triggerFullTextSearch('', { immediate: true });
      APP.schedule();
      return;
    }
    if (FT.mode === 'fulltext') {
      e.preventDefault();
      e.stopPropagation();
      setSidebarSearchMode('name');
      W?.sideSearch?.blur();
    }
    return;
  }
  if (e.key === 'Enter' && FT.mode === 'fulltext') {
    e.preventDefault();
    const q = (W?.sideSearch?.value || '').trim();
    if (!q) return;
    const key = currentFilterKey(q);
    if (FT.status === 'ok' && FT.activeKey === key && FT.data?.hits?.length) {
      jumpToSessionSearchHit(FT.data.hits[0]);
    } else {
      triggerFullTextSearch(q, { immediate: true });
    }
  }
}

export function renderNameModeFullTextHint(rawQuery) {
  const trimmed = String(rawQuery || '').trim();
  if (!trimmed) return null;
  const previewQ = trimmed.length > 26 ? `${trimmed.slice(0, 26)}…` : trimmed;
  return h('button', {
    type: 'button',
    class: 'ws-ft-cta-btn',
    onclick: () => setSidebarSearchMode('fulltext', { focus: true, immediate: true }),
  },
  h('span', { class: 'ws-ft-cta-main' },
    span('ws-ft-cta-ico', '⌕'),
    span('ws-ft-cta-txt', L(`全文搜索所有会话正文：「${previewQ}」`, `Search all transcripts for "${previewQ}"`))),
  h('kbd', { class: 'ws-ft-cta-kbd' }, '⌘K'));
}

function buildHighlightedSnippetNode(snippet, matchSpans, keywords) {
  const text = String(snippet || '');
  if (!text) return span('ws-ft-snippet muted', '—');

  const spans = [];
  if (Array.isArray(matchSpans) && matchSpans.length) {
    for (const pair of matchSpans) {
      const s = Number(pair?.[0]);
      const e = Number(pair?.[1]);
      if (Number.isInteger(s) && Number.isInteger(e) && s >= 0 && e > s && e <= text.length) {
        spans.push([s, e]);
      }
    }
  } else if (Array.isArray(keywords) && keywords.length) {
    const lower = text.toLowerCase();
    for (const kw of keywords) {
      const needle = String(kw || '').toLowerCase();
      if (!needle) continue;
      let from = 0;
      while (from < lower.length) {
        const idx = lower.indexOf(needle, from);
        if (idx < 0) break;
        spans.push([idx, idx + needle.length]);
        from = idx + Math.max(1, needle.length);
      }
    }
    spans.sort((a, b) => a[0] - b[0] || b[1] - a[1]);
  }

  if (!spans.length) {
    return span('ws-ft-snippet', text);
  }

  const merged = [];
  for (const [s, e] of spans) {
    const last = merged[merged.length - 1];
    if (last && s <= last[1]) {
      last[1] = Math.max(last[1], e);
    } else {
      merged.push([s, e]);
    }
  }

  const wrap = h('div', { class: 'ws-ft-snippet' });
  let cursor = 0;
  for (const [s, e] of merged) {
    if (s > cursor) {
      wrap.appendChild(document.createTextNode(text.slice(cursor, s)));
    }
    wrap.appendChild(h('mark', { class: 'ws-search-mark' }, text.slice(s, e)));
    cursor = e;
  }
  if (cursor < text.length) {
    wrap.appendChild(document.createTextNode(text.slice(cursor)));
  }
  return wrap;
}

function flashMessageElement(target) {
  if (!target) return false;
  // Expand collapsed intermediate or system turn `<details>` so the matched text is visible.
  const details = target.tagName === 'DETAILS' ? target : target.querySelector('details.msg-mid-details, details.msg-sys-details');
  if (details && !details.open) {
    const summary = details.querySelector('summary');
    if (summary) summary.click();
    details.open = true;
  }
  if (APP.scrollToTimelineElement?.(target, { align: 'center', flash: true, flashMs: 1400 })) {
    return true;
  }
  target.scrollIntoView({ behavior: 'smooth', block: 'center' });
  target.classList.remove('turn-flash');
  void target.offsetWidth;
  target.classList.add('turn-flash');
  setTimeout(() => target.classList.remove('turn-flash'), 1400);
  return true;
}

export async function jumpToSessionSearchHit(hit) {
  if (!hit?.session_id) return;
  const sid = hit.session_id;
  const msgIdx = Number.isFinite(hit.message_index) ? hit.message_index : 0;

  UI.mobileSessionsOpen = false;
  if (hit.agent !== 'shell' && UI.outputMode !== 'reading') {
    UI.outputMode = 'reading';
  }
  UI.jumpLockUntil = Date.now() + 1200;
  APP.openSession(sid);

  if (hit.agent === 'shell') return;

  let tr = S.transcripts.get(sid);
  if (!tr || tr.state !== 'ok') {
    try {
      await APP.loadTranscript(sid, { silent: false });
    } catch (err) {
      console.debug('transcript load before search jump skipped:', err);
    }
    tr = S.transcripts.get(sid);
  }

  if (tr?.hasMore && msgIdx < (tr.startSeq || 0)) {
    try {
      await APP.loadAllTranscript(sid);
    } catch (err) {
      console.debug('full transcript load before search jump skipped:', err);
    }
  }

  const tryScroll = (attempt = 0) => {
    if (UI.selSession !== sid) return;
    UI.jumpLockUntil = Date.now() + 900;
    const vp = UI.wsShell?.vp || document;
    const exact = vp.querySelector(`[data-msg-seq="${msgIdx}"]`);
    if (exact && flashMessageElement(exact)) return;
    if (attempt < 8) {
      setTimeout(() => tryScroll(attempt + 1), 65);
    }
  };
  requestAnimationFrame(() => tryScroll(0));
}

export function patchSidebarFullTextResults(W, rawQuery) {
  const q = String(rawQuery || '').trim();
  const wantKey = currentFilterKey(q);
  if (q && FT.requestedKey !== wantKey && FT.activeKey !== wantKey) {
    triggerFullTextSearch(q, { immediate: false });
  } else if (!q && FT.status !== 'idle') {
    FT.status = 'idle';
    FT.data = null;
    FT.err = '';
  }

  const lang = getLang();
  const curSid = UI.selSession || '';
  const renderSig = `${lang}|${FT.status}|${wantKey}|${FT.err}|${FT.data?.took_ms ?? ''}|${FT.data?.total_hits ?? ''}|${(FT.data?.hits || []).length}|${curSid}`;
  if (W.sideCount) {
    const cnt = q && FT.status === 'ok' ? String(FT.data?.total_hits || 0) : '0';
    if (W.sideCount.textContent !== cnt) W.sideCount.textContent = cnt;
  }
  if (FT.renderSig === renderSig && W.sideList.dataset.ftMode === '1') {
    return;
  }
  FT.renderSig = renderSig;
  W.sideList.dataset.ftMode = '1';

  if (!q) {
    W.sideList.replaceChildren(
      h('div', { class: 'ws-ft-empty' },
        h('div', { class: 'ws-ft-empty-title' }, L('跨主机会话正文搜索', 'Cross-Host Transcript Search')),
        h('div', { class: 'ws-ft-empty-sub' }, L(
          '输入中英文关键词（支持空格多词组合），同时检索本机与远端 SSH / Peer 缓存的全部会话聊天内容。',
          'Enter one or more space-separated keywords to search across local and mirrored remote session transcripts.',
        )),
        h('div', { class: 'row', style: 'justify-content:center;margin-top:6px' },
          btn(L('返回会话列表', 'Back to Sessions'), {
            cls: 'ghost xs',
            onclick: () => setSidebarSearchMode('name'),
          }))),
    );
    return;
  }

  if (FT.status === 'loading' && (!FT.data || FT.activeKey !== wantKey)) {
    W.sideList.replaceChildren(
      h('div', { class: 'ws-ft-status' },
        span('ws-ft-spinner', ''),
        span('muted', L('正在检索跨主机会话正文…', 'Searching session transcripts…'))),
    );
    return;
  }

  if (FT.status === 'err') {
    W.sideList.replaceChildren(
      h('div', { class: 'ws-ft-empty is-err' },
        h('div', { class: 'ws-ft-empty-title' }, L('全文搜索失败', 'Search Failed')),
        h('div', { class: 'ws-ft-empty-sub' }, FT.err || L('未知错误', 'Unknown error')),
        h('div', { class: 'row', style: 'justify-content:center;margin-top:6px' },
          btn(L('重试', 'Retry'), {
            cls: 'sm',
            onclick: () => triggerFullTextSearch(q, { immediate: true }),
          }))),
    );
    return;
  }

  const hits = Array.isArray(FT.data?.hits) ? FT.data.hits : [];
  const keywords = Array.isArray(FT.data?.keywords) ? FT.data.keywords : [];
  if (!hits.length) {
    W.sideList.replaceChildren(
      h('div', { class: 'ws-ft-empty' },
        h('div', { class: 'ws-ft-empty-title' }, L('未找到匹配的会话正文', 'No Matching Messages')),
        h('div', { class: 'ws-ft-empty-sub' }, L(
          UI.showEnded
            ? '所有活跃与已结束会话中均无匹配内容，可尝试精简关键词。'
            : '当前活跃会话中无匹配内容，可勾选上方「含已结束」扩大范围。',
          UI.showEnded
            ? 'No matches found across active or ended sessions.'
            : 'No matches in active sessions. Enable "Show ended" above to search archived sessions.',
        ))),
    );
    return;
  }

  // Group hits by session while preserving backend relevance rank order.
  const groups = [];
  const groupBySid = new Map();
  for (const hit of hits) {
    let g = groupBySid.get(hit.session_id);
    if (!g) {
      g = { sessionId: hit.session_id, head: hit, hits: [] };
      groupBySid.set(hit.session_id, g);
      groups.push(g);
    }
    g.hits.push(hit);
  }

  const summaryBar = h('div', { class: 'ws-ft-summary' },
    span('tabular', L(
      `共 ${FT.data?.total_hits || hits.length} 处匹配 · ${groups.length} 个会话`,
      `${FT.data?.total_hits || hits.length} matches · ${groups.length} sessions`,
    )),
    typeof FT.data?.took_ms === 'number'
      ? span('dim mono', `${FT.data.took_ms}ms`)
      : null);

  const groupNodes = groups.map((g) => {
    const h0 = g.head;
    const liveSess = S.sessions.get(g.sessionId);
    const label = liveSess
      ? sessionLabel(liveSess)
      : (h0.tmux_label || h0.tmux_target || g.sessionId);
    const hid = h0.host_id || 'local';
    const hostBadgeTxt = isRemoteHost(hid)
      ? (h0.host_display_name || hostDisplayName(hid, liveSess))
      : L('本机', 'local');
    const isSel = curSid === g.sessionId;

    return h('div', { class: `ws-ft-group${isSel ? ' is-selected' : ''}`, 'data-sid': g.sessionId },
      h('div', { class: 'ws-ft-group-head' },
        h('span', { class: 'ws-ft-group-title-wrap' },
          h('i', { class: `dot dot-${h0.state || 'idle'}` }),
          span('ws-ft-group-title trunc', label)),
        h('span', { class: 'ws-ft-group-badges' },
          span(`ws-ft-host${isRemoteHost(hid) ? ' is-remote' : ''}`, hostBadgeTxt),
          agentTag(h0))),
      h('div', { class: 'ws-ft-hit-list' },
        ...g.hits.map((hit) => {
          const isUser = hit.role === 'user';
          return h('button', {
            type: 'button',
            class: 'ws-ft-hit',
            'data-sid': hit.session_id,
            'data-msg-idx': String(hit.message_index),
            onclick: () => jumpToSessionSearchHit(hit),
          },
          h('div', { class: 'ws-ft-hit-meta' },
            span(`ws-ft-role ${isUser ? 'is-user' : 'is-assistant'}`, isUser ? L('你', 'You') : 'AI'),
            span('ws-ft-seq mono dim', `#${(hit.message_index || 0) + 1}`),
            hit.match_count > 1
              ? span('ws-ft-cnt tabular', L(`${hit.match_count} 处`, `${hit.match_count}×`))
              : null,
            hit.updated_ms ? span('ws-ft-time tabular dim', ago(hit.updated_ms)) : null),
          buildHighlightedSnippetNode(hit.snippet, hit.match_spans, keywords));
        })));
  });

  W.sideList.replaceChildren(summaryBar, ...groupNodes);
}

export function syncNameModeCtaSlot(W, rawQuery) {
  const slot = W?.sideFtCtaSlot;
  if (!slot) return;
  const trimmed = FT.mode === 'name' ? String(rawQuery || '').trim() : '';
  const lang = getLang();
  const sig = trimmed ? `${lang}:${trimmed}` : '';
  if (slot._sig === sig) return;
  slot._sig = sig;
  if (!trimmed) {
    slot.classList.add('ws-hidden');
    slot.replaceChildren();
    return;
  }
  const cta = renderNameModeFullTextHint(trimmed);
  slot.classList.remove('ws-hidden');
  slot.replaceChildren(cta);
}

export function initSessionSearchShortcuts() {
  if (FT.shortcutsBound || typeof document === 'undefined') return;
  FT.shortcutsBound = true;
  document.addEventListener('keydown', (e) => {
    if ((e.metaKey || e.ctrlKey) && !e.altKey && !e.shiftKey && String(e.key || '').toLowerCase() === 'k') {
      if (S.authNeeded || UI.modal || document.querySelector('dialog[open]')) return;
      e.preventDefault();
      if (UI.focusMode) APP.setFocusMode(false, { silent: true });
      if (UI.view !== 'workspace') {
        APP.go('workspace');
      }
      if (window.innerWidth <= 960) {
        UI.mobileSessionsOpen = true;
      }
      setSidebarSearchMode('fulltext', { focus: true, select: true, immediate: true });
    }
  });
}
