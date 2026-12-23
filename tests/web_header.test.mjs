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

const {
  APP,
  S,
  UI,
  bumpSessionsRev,
  currentSession,
  getSplitWindowKeys,
  hydrateSessions,
  pickDefaultSession,
  rootSessions,
} = await import('../web/js/store.js');
const { setLang } = await import('../web/js/i18n.js');
const { buildTelemetryStrip, patchTelemetryStripEl } = await import('../web/js/dom.js');
const { buildSessionLineagePills } = await import('../web/js/rollover.js');

APP.loadSessionOutput = () => {};
APP.rerender = () => {};
APP.compactAgyDb = () => {};
APP.openDrawer = () => {};

function resetStore() {
  S.sessions.clear();
  if (S.agyDbSizes instanceof Map) S.agyDbSizes.clear();
  else S.agyDbSizes = new Map();
  if (S.autoCompactAgyOnIdle instanceof Set) S.autoCompactAgyOnIdle.clear();
  else S.autoCompactAgyOnIdle = new Set();
  UI.busy.clear();
  UI.showEnded = false;
  UI.view = 'workspace';
  UI.arg = '';
  UI.selSession = null;
  UI.modal = null;
  bumpSessionsRev();
}

test('sidebar hides rolled-over predecessors by default and reveals them when showEnded is true', () => {
  setLang('zh');
  resetStore();

  const s1 = {
    session_id: 's1',
    host_id: 'local',
    agent: 'agy',
    state: 'suspended',
    pane: '%1',
    tmux_target: 'proj:1.0',
    rollover_to: 's2',
    last_event_ms: 100,
  };
  const s2 = {
    session_id: 's2',
    host_id: 'local',
    agent: 'agy',
    state: 'idle',
    pane: '%2',
    tmux_target: 'proj:1.1',
    rollover_from: 's1',
    last_event_ms: 200,
  };

  hydrateSessions([s1, s2]);
  assert.deepEqual(rootSessions().map((x) => x.session_id), ['s2']);
  assert.equal(getSplitWindowKeys().has('local|proj:1'), false);

  UI.showEnded = true;
  bumpSessionsRev();
  assert.deepEqual(rootSessions().map((x) => x.session_id).sort(), ['s1', 's2']);
});

test('selection guard keeps hidden rolled-over predecessor selected when opened directly', () => {
  setLang('zh');
  resetStore();

  const s1 = {
    session_id: 's1',
    host_id: 'local',
    agent: 'agy',
    state: 'suspended',
    pane: '',
    rollover_to: 's2',
  };
  const s2 = {
    session_id: 's2',
    host_id: 'local',
    agent: 'agy',
    state: 'idle',
    pane: '%2',
    rollover_from: 's1',
  };

  hydrateSessions([s1, s2]);
  UI.view = 'workspace';
  UI.arg = 's1';
  UI.selSession = 's1';

  pickDefaultSession();
  assert.equal(UI.selSession, 's1');
  assert.equal(currentSession()?.session_id, 's1');

  UI.arg = '';
  pickDefaultSession();
  assert.equal(UI.selSession, 's1');
  assert.equal(currentSession()?.session_id, 's1');

  hydrateSessions([s1, s2]);
  assert.equal(UI.selSession, 's1');
  assert.equal(currentSession()?.session_id, 's1');
});

test('lineage pills expose icon, collapsible label span, and aria-label', () => {
  setLang('zh');
  resetStore();

  const s1 = { session_id: 's1', agent: 'agy', state: 'suspended', tmux_label: 'wf-1', rollover_to: 's2' };
  const s2 = { session_id: 's2', agent: 'agy', state: 'suspended', tmux_label: 'wf-2', rollover_from: 's1', rollover_to: 's3' };
  const s3 = { session_id: 's3', agent: 'agy', state: 'idle', tmux_label: 'wf-3', rollover_from: 's2' };
  hydrateSessions([s1, s2, s3]);

  const pills = buildSessionLineagePills(s2);
  assert.equal(pills.length, 2);

  for (const pill of pills) {
    assert.ok(pill.querySelector('.ws-lineage-ico'));
    assert.ok(pill.querySelector('.ws-lineage-lbl'));
    assert.ok(pill.getAttribute('aria-label'));
  }
  assert.equal(pills[0].getAttribute('aria-label'), '前序会话');
  assert.equal(pills[1].getAttribute('aria-label'), '当前接力会话');
});

test('telemetry DB thresholds gate inline pill, popover warning, alert dot, armed, and busy states', () => {
  setLang('zh');
  resetStore();

  const sid = 'agy-db-test';
  const sess = { session_id: sid, agent: 'agy', state: 'idle', metrics: { context_used_pct: 40 } };

  // 150 MB idle: inline pill hidden, popover DB row visible & warn, summary alert dot visible
  S.agyDbSizes.set(sid, 150 * 1048576);
  const strip = buildTelemetryStrip(sess);
  const refs = strip._telRefs;
  assert.equal(refs.dbBtn.classList.contains('ws-hidden'), true);
  assert.equal(refs.dbRowV.classList.contains('ws-hidden'), false);
  assert.equal(refs.dbRowV.classList.contains('is-warn'), true);
  assert.equal(refs.dbValEl.textContent, '150 MB');
  assert.equal(refs.sumAlertEl.classList.contains('ws-hidden'), false);

  // 410 MB idle: inline pill visible, text DB 410 MB, class is-high
  S.agyDbSizes.set(sid, 410 * 1048576);
  patchTelemetryStripEl(strip, sess);
  assert.equal(refs.dbBtn.classList.contains('ws-hidden'), false);
  assert.equal(refs.dbBtn.textContent, 'DB 410 MB');
  assert.equal(refs.dbBtn.classList.contains('is-high'), true);
  assert.equal(refs.dbRowV.classList.contains('is-high'), true);
  assert.equal(refs.sumAlertEl.classList.contains('ws-hidden'), true);

  // 150 MB working + armed: inline pill visible with armed text & class
  S.agyDbSizes.set(sid, 150 * 1048576);
  sess.state = 'working';
  S.autoCompactAgyOnIdle.add(sid);
  patchTelemetryStripEl(strip, sess);
  assert.equal(refs.dbBtn.classList.contains('ws-hidden'), false);
  assert.match(refs.dbBtn.textContent, /待压/);
  assert.equal(refs.dbBtn.classList.contains('is-armed'), true);
  assert.equal(refs.dbActBtn.textContent, '取消预约');

  // Busy compacting: both inline and popover buttons disabled with compacting text
  UI.busy.add(`compact-db:${sid}`);
  patchTelemetryStripEl(strip, sess);
  assert.equal(refs.dbBtn.textContent, '压缩中…');
  assert.equal(refs.dbBtn.disabled, true);
  assert.equal(refs.dbActBtn.textContent, '压缩中…');
  assert.equal(refs.dbActBtn.disabled, true);
});

test('telemetry summary renders tone classes, hides missing tps, and shows empty state', () => {
  setLang('zh');
  resetStore();

  const sid = 'tel-sum-1';
  const strip = buildTelemetryStrip({
    session_id: sid,
    agent: 'codex',
    state: 'idle',
    metrics: { context_used_pct: 88, tps: null },
  });
  const refs = strip._telRefs;
  assert.equal(refs.emptyEl.classList.contains('ws-hidden'), true);
  assert.equal(refs.sumBtn.classList.contains('ws-hidden'), false);
  assert.equal(refs.sumCtxEl.textContent, '88%');
  assert.equal(refs.sumCtxEl.classList.contains('ws-tel-high'), true);
  assert.equal(refs.sumTpsEl.classList.contains('ws-hidden'), true);

  // Empty state (no metrics & no DB)
  patchTelemetryStripEl(strip, { session_id: sid, agent: 'codex', state: 'idle', metrics: null });
  assert.equal(refs.emptyEl.classList.contains('ws-hidden'), false);
  assert.equal(refs.sumBtn.classList.contains('ws-hidden'), true);
  assert.equal(refs.popEl.classList.contains('ws-hidden'), true);
});

test('patchTelemetryStripEl preserves node identity across updates', () => {
  setLang('zh');
  resetStore();

  const sid = 'tel-identity';
  const strip = buildTelemetryStrip({
    session_id: sid,
    agent: 'agy',
    state: 'working',
    metrics: { context_used_pct: 52, tps: 80.2 },
  });
  const sumBefore = strip._telRefs.sumBtn;
  const popBefore = strip._telRefs.popEl;

  patchTelemetryStripEl(strip, {
    session_id: sid,
    agent: 'agy',
    state: 'working',
    metrics: { context_used_pct: 69, tps: 112.5 },
  });

  assert.equal(strip._telRefs.sumBtn, sumBefore);
  assert.equal(strip._telRefs.popEl, popBefore);
  assert.equal(strip._telRefs.sumCtxEl.textContent, '69%');
  assert.equal(strip._telRefs.sumTpsEl.textContent, '112.5 tok/s');
});

test('popover usage button opens usage modal', () => {
  setLang('zh');
  resetStore();

  const strip = buildTelemetryStrip({
    session_id: 'tel-usage',
    agent: 'agy',
    state: 'idle',
    metrics: {
      total_input_tokens: 1200000,
      total_output_tokens: 300000,
      total_cache_read_tokens: 600000,
    },
  });
  const usageBtn = strip._telRefs.popEl.querySelector('.ws-tel-usage');
  assert.ok(usageBtn);
  usageBtn.click();
  assert.equal(UI.modal, 'usage');
});
