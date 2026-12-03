// starfane web console — composer `@file` workspace path autocomplete popover
import { errText, h, shorthand, span } from './dom.js';
import { fetchSessionFilesApi } from './api.js';
import { L } from './i18n.js';
import { S, UI } from './store.js';
import { autoGrow, closeSlashMenu, saveComposerSelection } from './composer.js';

const FILE_SUGGEST_DEBOUNCE_MS = 120;
const CLIENT_ROOT_CACHE_TTL_MS = 12_000;
const MAX_AT_TOKEN_LEN = 160;

const FS = {
  open: false,
  sid: null,
  start: 0,
  end: 0,
  query: '',
  items: [],
  idx: 0,
  status: 'idle', // 'idle' | 'loading' | 'ok' | 'err'
  root: '',
  totalIndexed: 0,
  err: '',
  reqSeq: 0,
  timer: 0,
  fullRootCache: new Map(), // sid -> { entries, root, totalIndexed, expiresMs }
  outsideBound: false,
};

function isAllowedAtBoundaryChar(ch) {
  if (!ch) return true;
  return /\s/.test(ch) || '([{"\'`，。：；、<>'.includes(ch);
}

/**
 * Detect `@<token>` immediately preceding `caretPos` when selection is collapsed.
 * Avoids triggering inside email addresses or `user@host` tokens.
 */
export function detectAtFileToken(value, caretPos) {
  if (typeof value !== 'string' || caretPos == null || caretPos < 1) return null;
  const before = value.slice(0, caretPos);
  let atIdx = -1;
  const minPos = Math.max(0, caretPos - MAX_AT_TOKEN_LEN - 1);
  for (let i = caretPos - 1; i >= minPos; i--) {
    const ch = before[i];
    if (/\s/.test(ch)) return null;
    if (ch === '@') {
      const prev = i > 0 ? before[i - 1] : '';
      if (!isAllowedAtBoundaryChar(prev)) return null;
      atIdx = i;
      break;
    }
  }
  if (atIdx < 0) return null;
  const query = before.slice(atIdx + 1);
  if (query.length > MAX_AT_TOKEN_LEN) return null;
  return { start: atIdx, end: caretPos, query };
}

export function isFileSuggestOpen() {
  return FS.open;
}

export function closeFileSuggestMenu() {
  clearTimeout(FS.timer);
  FS.reqSeq++;
  FS.open = false;
  FS.items = [];
  FS.idx = 0;
  FS.status = 'idle';
  FS.err = '';
  const box = UI.wsShell?.comp?.fileSuggestEl;
  if (box) {
    box.classList.add('ws-hidden');
    box.replaceChildren();
  }
}

function syncFileSuggestActive() {
  const box = UI.wsShell?.comp?.fileSuggestEl;
  if (!box) return;
  for (const el of box.querySelectorAll('.file-suggest-item[data-fidx]')) {
    const on = Number(el.dataset.fidx) === FS.idx;
    el.classList.toggle('active', on);
    el.setAttribute('aria-selected', on ? 'true' : 'false');
    if (on) el.scrollIntoView({ block: 'nearest' });
  }
}

function localRankCached(entries, rawQuery, limit = 40) {
  const q = String(rawQuery || '').replace(/^@/, '').replace(/\\/g, '/').replace(/^\.\//, '').trim();
  if (!q) return entries.slice(0, limit);
  const ql = q.toLowerCase();
  const slashQ = `/${ql}`;
  const scored = [];
  for (const it of entries) {
    const pathLower = it.path.toLowerCase();
    const nameLower = it.name.toLowerCase();
    if (nameLower === ql || pathLower === ql) {
      scored.push([0, 0, it.path.length, it]);
    } else if (nameLower.startsWith(ql)) {
      scored.push([1, 0, it.path.length, it]);
    } else {
      const pos = pathLower.indexOf(ql);
      if (pos >= 0) {
        const sub = pos === 0 ? 0 : (pathLower.includes(slashQ) ? 1 : pos + 2);
        scored.push([2, sub, it.path.length, it]);
      } else {
        let ni = 0;
        for (let i = 0; i < pathLower.length && ni < ql.length; i++) {
          if (pathLower[i] === ql[ni]) ni++;
        }
        if (ni === ql.length) {
          scored.push([3, pathLower.length, it.path.length, it]);
        }
      }
    }
  }
  scored.sort((a, b) => a[0] - b[0] || a[1] - b[1] || a[2] - b[2] || a[3].path.localeCompare(b[3].path));
  return scored.slice(0, limit).map((x) => x[3]);
}

export function renderFileSuggestMenu() {
  const box = UI.wsShell?.comp?.fileSuggestEl;
  if (!box) return;
  if (!FS.open || UI.composerMode !== 'direct') {
    box.classList.add('ws-hidden');
    box.replaceChildren();
    return;
  }

  const rootHint = FS.root ? shorthand(FS.root) : '';
  const headNode = h('div', { class: 'file-suggest-head' },
    span('file-suggest-title', L('引用工作区文件 (@file)', 'Workspace Files (@file)')),
    rootHint ? span('file-suggest-root mono trunc', rootHint) : null);

  let bodyNode;
  if (FS.status === 'loading' && !FS.items.length) {
    bodyNode = h('div', { class: 'file-suggest-empty muted' },
      L('正在检索工作区文件…', 'Indexing workspace files…'));
  } else if (FS.status === 'err' && !FS.items.length) {
    bodyNode = h('div', { class: 'file-suggest-empty is-err' }, FS.err || L('读取文件列表失败', 'Failed to list files'));
  } else if (!FS.items.length) {
    bodyNode = h('div', { class: 'file-suggest-empty muted' },
      FS.query
        ? L(`无匹配「@${FS.query}」的文件`, `No files matching "@${FS.query}"`)
        : L('当前会话目录暂无可索引文件', 'No workspace files found for this session'));
  } else {
    bodyNode = h('div', {
      class: 'file-suggest-list',
      role: 'listbox',
      'aria-label': L('工作区文件补全列表', 'Workspace file suggestions'),
    }, FS.items.map((it, flatIdx) => {
      const on = flatIdx === FS.idx;
      return h('button', {
        type: 'button',
        role: 'option',
        'aria-selected': on ? 'true' : 'false',
        class: `file-suggest-item${on ? ' active' : ''}`,
        'data-fidx': String(flatIdx),
        'data-fpath': it.path,
        onmousedown: (e) => e.preventDefault(),
        onmouseenter: () => { FS.idx = flatIdx; syncFileSuggestActive(); },
        onclick: () => applyFileSuggestItem(it),
      },
      h('span', { class: 'file-suggest-main' },
        span('file-suggest-ico mono', '📄'),
        span('file-suggest-name mono', it.name),
        it.dir ? span('file-suggest-dir mono trunc', `${it.dir}/`) : null),
      it.match_kind === 'fuzzy' ? span('tag file-suggest-fuzzy', L('模糊', 'fuzzy')) : null);
    }));
  }

  const countText = FS.totalIndexed > 0
    ? L(`${FS.items.length} / ${FS.totalIndexed} 文件`, `${FS.items.length} / ${FS.totalIndexed} files`)
    : L(`${FS.items.length} 文件`, `${FS.items.length} files`);

  const footNode = h('div', { class: 'slash-foot file-suggest-foot' },
    h('span', { class: 'slash-kbd-hint' }, L('↑↓ 选择 · Enter / Tab 插入 · Esc 关闭', '↑↓ select · Enter / Tab insert · Esc close')),
    h('span', { class: 'row-nowrap', style: 'gap:8px;margin-left:auto' },
      span('tabular', countText),
      h('button', {
        type: 'button',
        class: 'slash-close-btn',
        'aria-label': L('关闭文件补全菜单', 'Close file menu'),
        title: L('关闭', 'Close'),
        onmousedown: (e) => e.preventDefault(),
        onclick: () => closeFileSuggestMenu(),
      }, '×')));

  box.classList.remove('ws-hidden');
  box.replaceChildren(headNode, bodyNode, footNode);
}

export function applyFileSuggestItem(item) {
  const comp = UI.wsShell?.comp;
  const ta = comp?.ta;
  if (!ta || !item?.path) return;
  const sid = comp.sid;
  const { start, end } = FS;
  const curVal = ta.value || '';
  const safeStart = Math.max(0, Math.min(curVal.length, start));
  const safeEnd = Math.max(safeStart, Math.min(curVal.length, end));
  const head = curVal.slice(0, safeStart);
  const tail = curVal.slice(safeEnd);
  const needsTrailingSpace = !tail.length || !/^\s/.test(tail);
  const inserted = `@${item.path}${needsTrailingSpace ? ' ' : ''}`;
  const nextVal = head + inserted + tail;
  const caret = safeStart + inserted.length;

  closeFileSuggestMenu();
  ta.value = nextVal;
  if (sid) UI.drafts.set(`ws:msg:${sid}`, nextVal);
  autoGrow(ta);
  comp.syncTaMetrics?.();
  ta.focus({ preventScroll: true });
  ta.setSelectionRange(caret, caret);
  saveComposerSelection(ta);
}

export function updateFileSuggestFromInput(ta, sid, { composing = false } = {}) {
  bindFileSuggestOutsideClick();
  if (composing || !ta || !sid || UI.composerMode !== 'direct') {
    closeFileSuggestMenu();
    return;
  }
  const sess = S.sessions.get(sid);
  if (!sess || sess.agent === 'shell' || sess.is_subagent || sess.state === 'ended') {
    closeFileSuggestMenu();
    return;
  }
  const pos = ta.selectionStart;
  if (pos == null || pos !== ta.selectionEnd) {
    closeFileSuggestMenu();
    return;
  }
  const tok = detectAtFileToken(ta.value || '', pos);
  if (!tok) {
    closeFileSuggestMenu();
    return;
  }

  if (UI.slash?.open) {
    closeSlashMenu();
  }

  const prevSelectedPath = FS.open && FS.items[FS.idx]?.path;
  FS.open = true;
  FS.sid = sid;
  FS.start = tok.start;
  FS.end = tok.end;
  FS.query = tok.query;

  // Instant optimistic filter if we already cached the complete workspace list for this session.
  const cachedFull = FS.fullRootCache.get(sid);
  if (cachedFull && Date.now() < cachedFull.expiresMs) {
    const quick = localRankCached(cachedFull.entries, tok.query, 40);
    const nextIdx = prevSelectedPath ? Math.max(0, quick.findIndex((x) => x.path === prevSelectedPath)) : 0;
    FS.items = quick;
    FS.idx = nextIdx;
    FS.root = cachedFull.root;
    FS.totalIndexed = cachedFull.totalIndexed;
    FS.status = 'ok';
    renderFileSuggestMenu();
    return;
  }

  clearTimeout(FS.timer);
  const seq = ++FS.reqSeq;
  if (!FS.items.length) {
    FS.status = 'loading';
    renderFileSuggestMenu();
  }

  const runFetch = async () => {
    try {
      const res = await fetchSessionFilesApi(sid, { q: tok.query, limit: 40 });
      if (seq !== FS.reqSeq || !FS.open || FS.sid !== sid) return;
      const items = Array.isArray(res?.items) ? res.items : [];
      const total = Number(res?.total_indexed) || items.length;
      if (!tok.query && !res?.truncated && items.length > 0 && items.length === total) {
        if (FS.fullRootCache.size >= 24) FS.fullRootCache.clear();
        FS.fullRootCache.set(sid, {
          entries: items,
          root: res?.root || '',
          totalIndexed: total,
          expiresMs: Date.now() + CLIENT_ROOT_CACHE_TTL_MS,
        });
      }
      const curPath = FS.items[FS.idx]?.path || prevSelectedPath;
      let nextIdx = curPath ? items.findIndex((x) => x.path === curPath) : 0;
      if (nextIdx < 0) nextIdx = 0;
      FS.items = items;
      FS.idx = nextIdx;
      FS.root = res?.root || sess.git_root || sess.cwd || '';
      FS.totalIndexed = total;
      FS.status = 'ok';
      FS.err = '';
    } catch (e) {
      if (seq !== FS.reqSeq || !FS.open) return;
      FS.status = 'err';
      FS.err = errText(e);
      FS.items = [];
      FS.idx = 0;
    }
    renderFileSuggestMenu();
  };

  if (!tok.query) {
    runFetch();
  } else {
    FS.timer = setTimeout(runFetch, FILE_SUGGEST_DEBOUNCE_MS);
  }
}

export function handleFileSuggestKeydown(e) {
  if (!FS.open) return false;
  if (e.isComposing || e.keyCode === 229) return false;

  if (e.key === 'Escape') {
    e.preventDefault();
    e.stopPropagation();
    closeFileSuggestMenu();
    return true;
  }

  const len = FS.items.length;
  if (!len) return false;

  if (e.key === 'ArrowDown') {
    e.preventDefault();
    FS.idx = (FS.idx + 1) % len;
    syncFileSuggestActive();
    return true;
  }
  if (e.key === 'ArrowUp') {
    e.preventDefault();
    FS.idx = (FS.idx - 1 + len) % len;
    syncFileSuggestActive();
    return true;
  }
  if (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey && !e.metaKey && !e.ctrlKey && !e.altKey)) {
    e.preventDefault();
    applyFileSuggestItem(FS.items[FS.idx]);
    return true;
  }
  return false;
}

function bindFileSuggestOutsideClick() {
  if (FS.outsideBound || typeof document === 'undefined') return;
  FS.outsideBound = true;
  document.addEventListener('click', (e) => {
    if (!FS.open) return;
    const inside = (
      typeof e.composedPath === 'function'
      && e.composedPath().some((n) => n instanceof Element && n.matches?.('.composer-card'))
    ) || Boolean(e.target?.closest?.('.composer-card'));
    if (!inside) {
      closeFileSuggestMenu();
    }
  });
}
