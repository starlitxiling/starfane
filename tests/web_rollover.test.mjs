import assert from 'node:assert/strict';
import test from 'node:test';

// Minimal DOM & storage harness so browser ES modules load cleanly in Node.
const memStorage = () => {
  const m = new Map();
  return {
    getItem: (k) => (m.has(k) ? m.get(k) : null),
    setItem: (k, v) => { m.set(k, String(v)); },
    removeItem: (k) => { m.delete(k); },
    clear: () => { m.clear(); },
  };
};

class FakeNode {
  constructor(nodeType, tagName = '') {
    this.nodeType = nodeType;
    this.tagName = tagName;
    this.className = '';
    this.textContent = '';
    this.nodeValue = '';
    this.value = '';
    this.title = '';
    this.disabled = false;
    this.hidden = false;
    this.dataset = {};
    this.style = { width: '', setProperty() {}, removeProperty() {} };
    this.attrs = new Map();
    this.listeners = new Map();
    this.children = [];
    this.classList = {
      _set: () => new Set(this.className.split(/\s+/).filter(Boolean)),
      add: (...cls) => {
        const s = this.classList._set();
        for (const c of cls) if (c) s.add(c);
        this.className = [...s].join(' ');
      },
      remove: (...cls) => {
        const s = this.classList._set();
        for (const c of cls) s.delete(c);
        this.className = [...s].join(' ');
      },
      toggle: (c, force) => {
        const s = this.classList._set();
        const has = s.has(c);
        const next = force === undefined ? !has : Boolean(force);
        if (next) s.add(c);
        else s.delete(c);
        this.className = [...s].join(' ');
        return next;
      },
      contains: (c) => this.classList._set().has(c),
    };
  }
  setAttribute(k, v) {
    this.attrs.set(k, String(v));
    if (k.startsWith('data-')) {
      const camel = k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      this.dataset[camel] = String(v);
    }
  }
  getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; }
  addEventListener(type, fn) {
    const arr = this.listeners.get(type) || [];
    arr.push(fn);
    this.listeners.set(type, arr);
  }
  dispatchEvent(ev) {
    const arr = this.listeners.get(ev.type) || [];
    for (const fn of arr) fn(ev);
    return true;
  }
  click() {
    this.dispatchEvent({ type: 'click', stopPropagation() {}, preventDefault() {} });
  }
  appendChild(child) {
    this.children.push(child);
    return child;
  }
  replaceChildren(...kids) {
    this.children = kids.filter((k) => k != null);
  }
  querySelector(sel) {
    for (const c of this.children) {
      if (!(c instanceof FakeNode)) continue;
      if (matchesSimpleSelector(c, sel)) return c;
      const found = c.querySelector(sel);
      if (found) return found;
    }
    return null;
  }
  querySelectorAll(sel) {
    const out = [];
    const walk = (n) => {
      for (const c of n.children || []) {
        if (!(c instanceof FakeNode)) continue;
        if (matchesSimpleSelector(c, sel)) out.push(c);
        walk(c);
      }
    };
    walk(this);
    return out;
  }
}

function matchesSimpleSelector(el, sel) {
  if (sel.startsWith('.')) return el.classList.contains(sel.slice(1));
  if (sel.startsWith('[') && sel.endsWith(']')) {
    const inner = sel.slice(1, -1);
    const eq = inner.indexOf('=');
    if (eq < 0) return el.attrs.has(inner);
    const k = inner.slice(0, eq);
    const v = inner.slice(eq + 1).replace(/^["']|["']$/g, '');
    return el.getAttribute(k) === v;
  }
  return el.tagName.toLowerCase() === sel.toLowerCase();
}

function collectText(node) {
  if (!node) return '';
  if (node.nodeType === 3) return node.nodeValue || '';
  if (node.textContent) return node.textContent;
  return (node.children || []).map(collectText).join('');
}

globalThis.Node = FakeNode;
globalThis.localStorage = memStorage();
globalThis.sessionStorage = memStorage();
globalThis.document = {
  hidden: false,
  documentElement: {
    lang: 'zh-CN',
    dataset: { lang: 'zh' },
    style: { setProperty() {}, removeProperty() {}, getPropertyValue: () => '' },
  },
  createElement: (tag) => new FakeNode(1, tag),
  createTextNode: (txt) => {
    const n = new FakeNode(3);
    n.nodeValue = String(txt ?? '');
    return n;
  },
  querySelector: () => null,
};
globalThis.window = {
  screen: { width: 1440, height: 900 },
  devicePixelRatio: 2,
  location: { search: '', hash: '#/workspace', hostname: '127.0.0.1' },
  matchMedia: () => ({ matches: false, addEventListener: () => {} }),
  APP: { openSession: () => {} },
};

const { S, UI } = await import('../web/js/store.js');
const { setLang } = await import('../web/js/i18n.js');
const { buildTelemetryStrip, patchTelemetryStripEl } = await import('../web/js/dom.js');
const {
  applyPendingAiSummary,
  buildSessionLineagePills,
  buildTimelineLineageBanner,
  canRolloverSession,
  closeRolloverModal,
  computeRolloverModalSig,
  computeSessionLineageSig,
  handleRolloverSummaryInput,
  openRolloverModal,
  renderRolloverModal,
  resolveRolloverChainHead,
} = await import('../web/js/rollover.js');
const { canCloseSessionWindow, canResumeSession } = await import('../web/js/overlays.js');

test('canRolloverSession enforces root active/suspended coding-agent rules', () => {
  assert.equal(canRolloverSession(null), false);
  assert.equal(canRolloverSession({ agent: 'agy', state: 'idle' }), true);
  assert.equal(canRolloverSession({ agent: 'codex', state: 'working' }), true);
  assert.equal(canRolloverSession({ agent: 'claude', state: 'error' }), true);
  assert.equal(canRolloverSession({ agent: 'agy', state: 'suspended' }), true);
  assert.equal(canRolloverSession({ agent: 'agy', state: 'ended' }), false);
  assert.equal(canRolloverSession({ agent: 'shell', state: 'idle' }), false);
  assert.equal(canRolloverSession({ agent: 'claude', state: 'idle', is_subagent: true }), false);
});

test('canResumeSession allows pane-less suspended sessions when resume_id is present', () => {
  assert.equal(canResumeSession({ agent: 'agy', state: 'suspended', pane: '', resume_id: 'res-1' }), true);
  assert.equal(canResumeSession({ agent: 'agy', state: 'suspended', pane: '%12', resume_id: null }), true);
  assert.equal(canResumeSession({ agent: 'agy', state: 'suspended', pane: '', resume_id: '' }), false);
  assert.equal(canResumeSession({ agent: 'agy', state: 'idle', pane: '', resume_id: 'res-1' }), false);
  assert.equal(canResumeSession({ agent: 'shell', state: 'suspended', pane: '%1', resume_id: 'res-1' }), false);
  assert.equal(canResumeSession({ agent: 'agy', state: 'suspended', is_subagent: true, pane: '', resume_id: 'res-1' }), false);
});

test('canCloseSessionWindow allows manual archive on pane-less suspended root sessions', () => {
  assert.equal(canCloseSessionWindow({ agent: 'claude', state: 'suspended', pane: '', rollover_to: 'next-1' }), true);
  assert.equal(canCloseSessionWindow({ agent: 'agy', state: 'suspended', pane: null }), true);
  assert.equal(canCloseSessionWindow({ agent: 'agy', state: 'idle', pane: '%5' }), true);
  assert.equal(canCloseSessionWindow({ agent: 'agy', state: 'idle', pane: '' }), false);
  assert.equal(canCloseSessionWindow({ agent: 'agy', state: 'ended', pane: '' }), false);
  assert.equal(canCloseSessionWindow({ agent: 'agy', state: 'suspended', is_subagent: true, pane: '' }), false);
});

test('buildSessionLineagePills and resolveRolloverChainHead handle chains, cycles, and reading-view jump', () => {
  setLang('zh');
  S.sessions.clear();
  const opened = [];
  window.APP.openSession = (sid) => opened.push({ sid, mode: UI.outputMode });
  UI.outputMode = 'raw';

  const s1 = { session_id: 's1', agent: 'agy', state: 'suspended', tmux_label: 'wf-1', rollover_to: 's2' };
  const s2 = { session_id: 's2', agent: 'agy', state: 'suspended', tmux_label: 'wf-2', rollover_from: 's1', rollover_to: 's3' };
  const s3 = { session_id: 's3', agent: 'agy', state: 'idle', tmux_label: 'wf-3', rollover_from: 's2' };
  S.sessions.set('s1', s1);
  S.sessions.set('s2', s2);
  S.sessions.set('s3', s3);

  assert.deepEqual(buildSessionLineagePills({ session_id: 'plain', agent: 'agy', state: 'idle' }), []);
  assert.equal(buildTimelineLineageBanner({ session_id: 'plain', agent: 'agy', state: 'idle' }), null);

  const head = resolveRolloverChainHead(s1);
  assert.equal(head.targetId, 's3');
  assert.equal(head.hops, 2);

  // Cycle guard
  s3.rollover_to = 's1';
  const cycHead = resolveRolloverChainHead(s1);
  assert.equal(cycHead.targetId, 's3');
  s3.rollover_to = undefined;

  const sigBefore = computeSessionLineageSig(s1);
  s3.state = 'working';
  assert.notEqual(computeSessionLineageSig(s1), sigBefore);

  const pills = buildSessionLineagePills(s2);
  assert.equal(pills.length, 2);
  pills[0].click(); // ↩ 前序会话
  assert.deepEqual(opened[0], { sid: 's1', mode: 'reading' });
  pills[1].click(); // ↪ 当前接力会话 -> walks to s3
  assert.equal(opened[1].sid, 's3');

  const banner = buildTimelineLineageBanner(s1);
  assert.ok(banner);
  assert.equal(banner.classList.contains('is-superseded'), true);
});

test('edit-safety invariant: late AI refine never overwrites user edits and surfaces 1-click banner', async () => {
  setLang('zh');
  S.sessions.clear();
  S.sessions.set('old-1', { session_id: 'old-1', host_id: 'local', agent: 'agy', state: 'idle', tmux_label: 'proj-main' });

  let resolveRefine;
  let capturedSignal;
  const origFetch = globalThis.fetch;
  globalThis.fetch = (url, opts) => {
    const u = String(url);
    if (u.endsWith('/rollover/prepare')) {
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => ({
          ok: true,
          data: {
            session_id: 'old-1',
            host_id: 'local',
            agent: 'agy',
            window_name: 'main',
            can_in_place: true,
            agy_db_size_bytes: 407 * 1024 * 1024,
            summary_md: '## Fast digest',
            lineage_footer_md: '- old_session_id: old-1',
            suggested_memory: { title: 'Conv', content: 'Use DST', tags: ['dst'] },
            refiner_available: true,
          },
        }),
      });
    }
    if (u.endsWith('/rollover/refine')) {
      capturedSignal = opts.signal;
      return new Promise((resolve) => {
        resolveRefine = () => resolve({
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            data: {
              refined: true,
              refined_by: 'claude',
              summary_md: '## AI condensed summary',
              suggested_memory: { title: 'AI Conv', content: 'Keep API minimal', tags: ['api'] },
            },
          }),
        });
      });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true, data: {} }) });
  };

  try {
    await openRolloverModal('old-1');
    // Let background startRolloverRefine enter fetch
    await Promise.resolve();
    assert.equal(UI.rollover.phase, 'ready');
    assert.equal(UI.rollover.summaryMd, '## Fast digest');
    assert.equal(UI.rollover.compactOldAgyDb, true);
    assert.equal(UI.rollover.refineState, 'running');
    assert.ok(capturedSignal);

    // Editing summary must NOT change computeRolloverModalSig (preserves textarea focus/IME)
    const sigBeforeEdit = computeRolloverModalSig();
    handleRolloverSummaryInput('## User edited summary');
    assert.equal(UI.rollover.userEdited, true);
    assert.equal(computeRolloverModalSig(), sigBeforeEdit);

    // Now let late AI refine resolve
    resolveRefine();
    await new Promise((r) => setTimeout(r, 10));

    // Invariant: user's text is untouched, pendingAiSummary holds AI draft
    assert.equal(UI.rollover.summaryMd, '## User edited summary');
    assert.equal(UI.rollover.pendingAiSummary, '## AI condensed summary');

    // Modal renders the 1-click banner
    const modal = new FakeNode(1, 'dialog');
    renderRolloverModal(modal);
    const banner = modal.querySelector('[data-rollover-ai-banner]');
    assert.ok(banner, 'Expected AI ready banner when userEdited is true');
    assert.match(collectText(banner), /AI 高密度版已就绪/);

    // Applying replaces summary cleanly and clears banner
    applyPendingAiSummary();
    assert.equal(UI.rollover.summaryMd, '## AI condensed summary');
    assert.equal(UI.rollover.pendingAiSummary, null);

    // Closing modal aborts any controller and clears UI.rollover
    closeRolloverModal();
    assert.equal(UI.rollover, null);
    assert.equal(UI.modal, null);
  } finally {
    globalThis.fetch = origFetch;
    closeRolloverModal();
  }
});

test('closeRolloverModal aborts an active AI refine request', async () => {
  S.sessions.clear();
  S.sessions.set('old-2', { session_id: 'old-2', host_id: 'local', agent: 'claude', state: 'idle' });
  let aborted = false;
  const origFetch = globalThis.fetch;
  globalThis.fetch = (url, opts) => {
    const u = String(url);
    if (u.endsWith('/rollover/prepare')) {
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => ({
          ok: true,
          data: { session_id: 'old-2', host_id: 'local', agent: 'claude', summary_md: 'init', refiner_available: true },
        }),
      });
    }
    if (u.endsWith('/rollover/refine')) {
      return new Promise((_, reject) => {
        opts.signal.addEventListener('abort', () => {
          aborted = true;
          reject(Object.assign(new Error('aborted'), { name: 'AbortError' }));
        });
      });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true, data: {} }) });
  };

  try {
    await openRolloverModal('old-2');
    await Promise.resolve();
    assert.equal(UI.rollover.refineState, 'running');
    closeRolloverModal();
    assert.equal(aborted, true);
    assert.equal(UI.rollover, null);
  } finally {
    globalThis.fetch = origFetch;
    closeRolloverModal();
  }
});

test('DB 407 MB pill is clickable when working and reflects armed auto-compact state', () => {
  setLang('zh');
  if (!(S.agyDbSizes instanceof Map)) S.agyDbSizes = new Map();
  if (!(S.autoCompactAgyOnIdle instanceof Set)) S.autoCompactAgyOnIdle = new Set();
  S.agyDbSizes.set('agy-1', 426737664); // 407 MiB
  S.autoCompactAgyOnIdle.delete('agy-1');

  const sess = { session_id: 'agy-1', agent: 'agy', state: 'working', metrics: {} };
  const strip = buildTelemetryStrip(sess);
  const dbBtn = strip._telRefs.dbBtn;

  assert.equal(dbBtn.disabled, false);
  assert.equal(dbBtn.textContent, 'DB 407 MB');
  assert.equal(dbBtn.classList.contains('is-high'), true);
  assert.equal(dbBtn.classList.contains('is-armed'), false);
  assert.match(dbBtn.title, /预约/);
  assert.match(dbBtn.title, /接力新开/);

  // Armed while working
  S.autoCompactAgyOnIdle.add('agy-1');
  patchTelemetryStripEl(strip, sess);
  assert.equal(dbBtn.disabled, false);
  assert.equal(dbBtn.textContent, 'DB 407 MB · 待压');
  assert.equal(dbBtn.classList.contains('is-armed'), true);
  assert.match(dbBtn.title, /取消预约/);

  // Idle state tooltip
  sess.state = 'idle';
  patchTelemetryStripEl(strip, sess);
  assert.equal(dbBtn.textContent, 'DB 407 MB');
  assert.equal(dbBtn.classList.contains('is-armed'), false);
  assert.match(dbBtn.title, /短暂休眠/);
});
