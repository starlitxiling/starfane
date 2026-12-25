import assert from 'node:assert/strict';
import test from 'node:test';

import {
  RawInputController,
  classifyDesktopLockHolders,
  encodeDshWorkspaceSlug,
} from '../crates/starfane-daemon/src/dsh_bridge.mjs';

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
    this._textContent = '';
    this.nodeValue = '';
    this.value = '';
    this.title = '';
    this.disabled = false;
    this.hidden = false;
    this.open = false;
    this.dataset = {};
    this.style = { width: '', minHeight: '', containIntrinsicSize: '', setProperty() {}, removeProperty() {} };
    this.attrs = new Map();
    this.listeners = new Map();
    this.children = [];
    this.parentNode = null;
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
  get isConnected() {
    let cur = this;
    while (cur) {
      if (cur === globalThis.document.body || cur.dataset?.connectedRoot === '1') return true;
      cur = cur.parentNode;
    }
    return false;
  }
  get textContent() {
    if (this.nodeType === 3) return this.nodeValue;
    if (!this.children.length) return this._textContent;
    return this.children.map((c) => (c instanceof FakeNode ? c.textContent : String(c ?? ''))).join('');
  }
  set textContent(v) {
    this._textContent = String(v ?? '');
    this.children = [];
  }
  setAttribute(k, v) {
    this.attrs.set(k, String(v));
    if (k === 'open') this.open = true;
    if (k.startsWith('data-')) {
      const camel = k.slice(5).replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      this.dataset[camel] = String(v);
    }
  }
  removeAttribute(k) {
    this.attrs.delete(k);
    if (k === 'open') this.open = false;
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
  appendChild(child) {
    if (child === null || child === undefined || child === false) return child;
    const node = child instanceof FakeNode ? child : globalThis.document.createTextNode(String(child));
    node.parentNode = this;
    this.children.push(node);
    return node;
  }
  append(...kids) {
    for (const k of kids) if (k != null && k !== false) this.appendChild(k);
  }
  removeChild(child) {
    const i = this.children.indexOf(child);
    if (i >= 0) {
      this.children.splice(i, 1);
      child.parentNode = null;
    }
    return child;
  }
  remove() {
    if (this.parentNode) this.parentNode.removeChild(this);
  }
  insertBefore(child, ref) {
    const node = child instanceof FakeNode ? child : globalThis.document.createTextNode(String(child));
    node.parentNode = this;
    const prev = this.children.indexOf(node);
    if (prev >= 0) this.children.splice(prev, 1);
    const idx = ref ? this.children.indexOf(ref) : -1;
    if (idx >= 0) this.children.splice(idx, 0, node);
    else this.children.push(node);
    return node;
  }
  get firstChild() { return this.children[0] || null; }
  get childNodes() { return this.children; }
  get nextSibling() {
    const p = this.parentNode;
    if (!p) return null;
    const i = p.children.indexOf(this);
    return i >= 0 ? (p.children[i + 1] || null) : null;
  }
  replaceChildren(...kids) {
    for (const old of this.children) if (old && typeof old === 'object') old.parentNode = null;
    this.children = [];
    this._textContent = '';
    for (const k of kids) if (k != null && k !== false) this.appendChild(k);
  }
  getBoundingClientRect() { return { top: 0, bottom: 0, left: 0, right: 0, width: 800, height: 600 }; }
  focus() {}
  blur() {}
  scrollIntoView() {}
  contains(node) {
    let cur = node;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentNode;
    }
    return false;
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
const docBody = new FakeNode(1, 'body');
globalThis.document = {
  hidden: false,
  activeElement: null,
  body: docBody,
  documentElement: {
    lang: 'zh-CN',
    dataset: { lang: 'zh' },
    style: { setProperty() {}, removeProperty() {}, getPropertyValue: () => '' },
    classList: new FakeNode(1, 'html').classList,
  },
  createElement: (tag) => new FakeNode(1, tag),
  createElementNS: (_ns, tag) => new FakeNode(1, tag),
  createTextNode: (txt) => {
    const n = new FakeNode(3);
    n.nodeValue = String(txt ?? '');
    return n;
  },
  createDocumentFragment: () => new FakeNode(11, '#fragment'),
  addEventListener: () => {},
  removeEventListener: () => {},
  querySelector: (sel) => docBody.querySelector(sel),
  querySelectorAll: (sel) => docBody.querySelectorAll(sel),
};
globalThis.window = {
  innerWidth: 1440,
  innerHeight: 900,
  screen: { width: 1440, height: 900 },
  devicePixelRatio: 2,
  location: { host: '127.0.0.1:27418', hostname: '127.0.0.1', protocol: 'http:', search: '', hash: '#/workspace' },
  matchMedia: () => ({ matches: false, addEventListener: () => {} }),
  requestAnimationFrame: () => 0,
  cancelAnimationFrame: () => {},
  addEventListener: () => {},
  removeEventListener: () => {},
};
globalThis.requestAnimationFrame = globalThis.window.requestAnimationFrame;
globalThis.cancelAnimationFrame = globalThis.window.cancelAnimationFrame;

const {
  APP,
  S,
  UI,
  addOptimisticTurn,
  bumpSessionsRev,
  hashMessage,
  hashStr,
  hydrateSessions,
  isSystemWakePrompt,
  pickDefaultSession,
  upsertSession,
} = await import('../web/js/store.js');
const { sessionNeedsLiveTail } = await import('../web/js/api.js');
const { buildOutputBody, collectUserPrompts, createWorkspaceShell, patchWorkspace } = await import('../web/js/workspace.js');

APP.loadSessionOutput = () => {};
APP.rerender = () => {};
APP.schedule = () => {};
APP.compactAgyDb = () => {};
APP.openDrawer = () => {};

test('classifyDesktopLockHolders releases only idle DeepSeek Harness Desktop and refuses busy or CLI holders', () => {
  const psIdle = [
    '24407     1 /Applications/DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness',
    '24427 24407 /Applications/DeepSeek Harness.app/Contents/Frameworks/DeepSeek Harness Helper.app/Contents/MacOS/DeepSeek Harness Helper --type=gpu-process',
    '24669 24407 /Applications/DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness --expose-internals /Applications/DeepSeek Harness.app/Contents/Resources/app.asar/dsh/node_modules/@deepseek-ai/dsh-desktop-host/lib/index.js',
  ].join('\n');

  assert.deepEqual(classifyDesktopLockHolders([24669], psIdle, false), {
    action: 'release',
    killPids: [24407, 24669],
  });

  // Recent `.zstd` write (< 15s) blocks release
  assert.equal(classifyDesktopLockHolders([24669], psIdle, true).action, 'busy_desktop');

  // Active child tool process under dsh-desktop-host blocks release
  const psBusyChild = `${psIdle}\n31002 24669 /bin/zsh -c adb devices`;
  assert.equal(classifyDesktopLockHolders([24669], psBusyChild, false).action, 'busy_desktop');

  // Another CLI `dsh --profile acp` holder is never killed
  const psCli = '41000 40999 /Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh --profile acp';
  assert.deepEqual(classifyDesktopLockHolders([41000], psCli, false), {
    action: 'non_desktop',
    pid: 41000,
  });

  assert.equal(encodeDshWorkspaceSlug('/Users/xiling/Work/Einsia/'), '--Users-xiling-Work-Einsia--');
});

test('RawInputController handles bracketed paste burst cleanly without dropping trailing enter', () => {
  const events = [];
  const ctrl = new RawInputController({ onEvent: (ev) => events.push(ev) });
  ctrl.feedBuffer(Buffer.from('\x1b[200~我已经装好了gmail，你看看然后再试试\x1b[201~\r', 'utf8'));
  ctrl.close();

  const pasted = events
    .filter((e) => e.type === 'paste_char')
    .map((e) => e.char)
    .join('');
  assert.equal(pasted, '我已经装好了gmail，你看看然后再试试');
  assert.equal(events[events.length - 1]?.type, 'enter');
});

test('hashMessage distinguishes CoT thought changes and sessionNeedsLiveTail activates on DSH optimistic send', () => {
  const m1 = { role: 'assistant', kind: 'final', text: '结论', thought: '第一步推理' };
  const m2 = { role: 'assistant', kind: 'final', text: '结论', thought: '第一步推理 + 第二步验证' };
  const m3 = { role: 'assistant', kind: 'final', text: '结论' };
  assert.notEqual(hashMessage(m1), hashMessage(m2));
  assert.notEqual(hashMessage(m1), hashMessage(m3));

  const sid = 'mac-xiling:tmux-%73';
  S.sessions.set(sid, { session_id: sid, agent: 'dsh', state: 'idle' });
  const tr = {
    state: 'ok',
    source: 'transcript',
    messages: [
      { role: 'user', text: 'hi' },
      { role: 'assistant', kind: 'final', text: 'hello' },
    ],
  };
  UI.optimisticTurns.delete(sid);
  assert.equal(sessionNeedsLiveTail(S.sessions.get(sid), tr), false);

  addOptimisticTurn(sid, { text: '我已经装好了gmail，你看看然后再试试', rawBefore: '我已经装好了gmail，你看看然后再试试' });
  assert.equal(sessionNeedsLiveTail(S.sessions.get(sid), tr), true);
  UI.optimisticTurns.delete(sid);
});

test('DSH 140-col streaming preview unwraps mid-word breaks, keeps sliced CoT in Thought box, and deduplicates committed steps', () => {
  const sid = 'mac-xiling:tmux-%73';
  const pane = 'mac-xiling:%73';
  UI.outputMode = 'reading';
  UI.open.clear();
  UI.optimisticTurns.delete(sid);

  const sess = {
    session_id: sid,
    host_id: 'mac-xiling',
    pane,
    agent: 'dsh',
    state: 'working',
    model: 'deepseek-v4.1-flash-1214',
    effort: 'low',
    tmux_session: 'zyj',
    tmux_window_name: 'mumu-google-register',
  };
  S.sessions.set(sid, sess);

  const step23Thought = 'Tools come from the session creation; enabling computer use now probably will not dynamically register tools on an existing ACP session.';
  const step24Thought = 'Desktop profile has ui-cua configured, Wait, Let me check the acp profile plugins list next.';

  // Simulate 140-col soft-wrapped terminal rows (`promptIdx < 0`, top of Step 23 sliced mid-thought):
  const slicedStep23Row1 = `${'x'.repeat(140 - 'from the session creation; enabling comput'.length)}from the session creation; enabling comput`;
  assert.equal(slicedStep23Row1.length, 140);
  const slicedStep23Row2 = 'er use now probably will not dynamically register tools on an existing ACP session.';

  const step24Row1Prefix = '[thought] Desktop profile has ';
  const step24Row1Mid = ' '.repeat(140 - step24Row1Prefix.length - 'ui-cua co'.length);
  const step24Row1 = `${step24Row1Prefix}${step24Row1Mid}ui-cua co`;
  assert.equal(step24Row1.length, 140);
  const step24Row2 = `nfigured,${' '.repeat(139 - 'nfigured,'.length - 'Wait, Let'.length)}Wait, Let`;
  assert.equal(step24Row2.length, 139);
  const step24Row3 = 'me check the acp profile plugins list next.';

  // Step 25 (UNCOMMITTED live streaming CoT): exact 140 cols ending mid-word `ne` -> `w request/header`
  const liveRow1Base = '[thought] So the user message came through; checking desktop vs acp profile for a ';
  const liveRow1 = `${liveRow1Base}${'ne'.padStart(140 - liveRow1Base.length, ' ')}`;
  assert.equal(liveRow1.length, 140);
  const liveRow2 = 'w request/header and verifying computer use availability.';

  const rawTail = [
    slicedStep23Row1,
    slicedStep23Row2,
    '● Bash(cat ~/.dsh/profiles/desktop/cordis.patch.yml)',
    '  ⎿ [completed] ui-cua: enabled',
    step24Row1,
    step24Row2,
    step24Row3,
    '● Bash(cat ~/.dsh/profiles/acp/cordis.patch.yml)',
    '  ⎿ [completed] plugins: {}',
    liveRow1,
    liveRow2,
    '⠋ Thinking…',
  ].join('\n');

  const trMessages = [
    { role: 'user', text: '我已经装好了gmail，你看看然后再试试', ts_ms: 1000 },
    {
      role: 'assistant',
      kind: 'intermediate',
      text: '',
      thought: `${'x'.repeat(98)}${step23Thought.slice('Tools come '.length)}`,
      tools: ['bash'],
      ts_ms: 2000,
    },
    {
      role: 'assistant',
      kind: 'intermediate',
      text: '',
      thought: step24Thought,
      tools: ['bash'],
      ts_ms: 3000,
    },
  ];
  S.transcripts.set(sid, {
    state: 'ok',
    source: 'transcript',
    startSeq: 0,
    totalMessages: trMessages.length,
    messages: trMessages,
    hash: 'h1',
    live_tail: rawTail,
    liveTailUpdatedMs: 5000,
    updatedMs: 5000,
  });
  S.previews.set(`${pane}:160`, {
    state: 'ok',
    text: rawTail,
    hash: hashStr(rawTail),
    paneWidth: 140,
    updatedMs: 4000,
  });

  const out = buildOutputBody(sess);
  const streamCard = out.node.querySelector('.is-dsh-streaming');
  assert.ok(streamCard, 'expected active .is-dsh-streaming card');
  const thoughtBox = streamCard.querySelector('.dsh-stream-thought');
  assert.ok(thoughtBox, 'streaming CoT must render inside .dsh-stream-thought box');
  const thoughtBodyText = streamCard.querySelector('.dsh-stream-thought-body')?.textContent || '';
  assert.ok(thoughtBodyText.includes('new request/header'), `expected unwrapped 'new request/header', got: ${thoughtBodyText}`);
  assert.ok(!thoughtBodyText.includes('cordis.patch.yml'), 'already-committed steps must not pile up in streaming card');
  assert.ok(!thoughtBodyText.includes('plugins list next'), 'already-committed Step 24 thought must be deduplicated');

  // Also test sliced top-of-window CoT when NO `[thought]` prefix survived in the 48-line window!
  const slicedOnlyTail = [
    'from the session creation; enabling comput'.padStart(140, 'y'),
    'er use now requires restarting with ui-cua enabled.',
    '⠋ Thinking…',
  ].join('\n');
  S.transcripts.set(sid, {
    ...S.transcripts.get(sid),
    live_tail: slicedOnlyTail,
    liveTailUpdatedMs: 6000,
  });
  const slicedOut = buildOutputBody(sess);
  const slicedStream = slicedOut.node.querySelector('.is-dsh-streaming');
  assert.ok(slicedStream, 'expected .is-dsh-streaming for sliced top CoT');
  const slicedThoughtText = slicedStream.querySelector('.dsh-stream-thought-body')?.textContent || '';
  assert.ok(
    slicedThoughtText.includes('enabling computer use now'),
    `sliced top CoT must render inside Thought box with unwrapped 'computer', got: ${slicedThoughtText}`,
  );

  // Earlier committed intermediate step collapses cleanly while latest committed step stays visible
  const collapsedMids = out.node.querySelectorAll('.msg-mid-details');
  assert.equal(collapsedMids.length, 1, 'earlier intermediate CoT step collapses while latest stays expanded');

  // `live-tail` details must stay closed when structured `.is-dsh-streaming` is active
  const liveTailEl = out.node.querySelector('.live-tail');
  assert.ok(liveTailEl, 'expected .live-tail details element');
  assert.equal(liveTailEl.open, false, '.live-tail must stay collapsed when .is-dsh-streaming is active');
});

test('patchWorkspace auto-closes live-tail once DSH streaming card activates without polluting UI.open', () => {
  const sid = 'mac-xiling:tmux-%73';
  const pane = 'mac-xiling:%73';
  UI.outputMode = 'reading';
  UI.selSession = sid;
  UI.open.clear();
  UI.optimisticTurns.delete(sid);

  const sess = {
    session_id: sid,
    host_id: 'mac-xiling',
    pane,
    agent: 'dsh',
    state: 'working',
    model: 'deepseek-v4.1-flash-1214',
    effort: 'low',
    tmux_session: 'zyj',
    tmux_window_name: 'mumu-google-register',
  };
  S.sessions.clear();
  S.sessions.set(sid, sess);

  // Tick 1: session just flipped to `working`, tail still shows idle prompt `❯ ` -> `dshPreview` is null, `autoOpenTail` is true!
  S.transcripts.set(sid, {
    state: 'ok',
    source: 'transcript',
    startSeq: 0,
    totalMessages: 2,
    messages: [
      { role: 'user', text: 'prev', ts_ms: 1000 },
      { role: 'assistant', kind: 'final', text: 'done', ts_ms: 2000 },
    ],
    hash: 'h-init',
    live_tail: '[deepseek-harness] session=dd133784\n❯ ',
    liveTailUpdatedMs: 6000,
    updatedMs: 6000,
  });

  const shell = createWorkspaceShell();
  docBody.replaceChildren(shell.errSlot, shell.grid);
  patchWorkspace(shell);

  const tailEl = shell.grid.querySelector('.live-tail');
  assert.ok(tailEl, 'expected .live-tail on tick 1');
  assert.equal(tailEl.open, true, 'live-tail auto-opens while dshPreview is not yet available');
  // Simulate Chromium firing async `toggle` after `<details open>` mounts into DOM:
  tailEl.dispatchEvent({ type: 'toggle' });
  assert.equal(UI.open.has(`tail:${sid}`), false, 'programmatic autoOpenTail must not pollute UI.open');

  // Tick 2: DSH starts streaming `[thought]` -> `dshPreview` becomes active, `autoOpenTail` becomes false!
  S.transcripts.set(sid, {
    ...S.transcripts.get(sid),
    live_tail: '❯ 帮我检查 Gmail\n[thought] 正在检查 MuMu 模拟器里的 Gmail 状态\n⠋ Thinking…',
    liveTailUpdatedMs: 7000,
  });
  patchWorkspace(shell);

  const streamCard = shell.grid.querySelector('.is-dsh-streaming');
  assert.ok(streamCard, 'expected .is-dsh-streaming card on tick 2');
  assert.equal(tailEl.open, false, 'live-tail must auto-close as soon as .is-dsh-streaming takes over');
  tailEl.dispatchEvent({ type: 'toggle' });
  assert.equal(UI.open.has(`tail:${sid}`), false);

  // Tick 3: Genuine user click opens `live-tail` manually -> `UI.open` records user preference and keeps it open
  tailEl.open = true;
  tailEl.dispatchEvent({ type: 'toggle' });
  assert.equal(UI.open.has(`tail:${sid}`), true, 'manual user toggle must persist in UI.open');

  S.transcripts.set(sid, {
    ...S.transcripts.get(sid),
    live_tail: '❯ 帮我检查 Gmail\n[thought] 正在检查 MuMu 模拟器里的 Gmail 状态（第 2 步）\n⠋ Thinking…',
    liveTailUpdatedMs: 8000,
  });
  patchWorkspace(shell);
  assert.equal(tailEl.open, true, 'manually opened live-tail stays open across streaming updates');
  UI.open.clear();
});

test('sending a message neither jumps UI.selSession to stale UI.arg nor reshuffles sidebar tmux groups/windows', () => {
  UI.view = 'workspace';
  UI.showEnded = false;
  UI.collapsedHosts.clear();
  UI.collapsedGroups.clear();
  UI.groupsInited = true;
  globalThis.history = { replaceState: () => {}, pushState: () => {} };

  // 1. Stale `UI.arg` must NEVER yank `UI.selSession` back to another window when `pickDefaultSession` runs on SSE/send!
  hydrateSessions([
    { session_id: 'win-a', host_id: 'local', agent: 'agy', state: 'idle', pane: '%10', tmux_target: 'anytoken:0.0', last_event_ms: 100 },
    { session_id: 'tmux-%52', host_id: 'local', agent: 'agy', state: 'idle', discovered_only: true, pane: '%52', tmux_target: 'teleop:12.0', last_event_ms: 200 },
  ]);
  UI.selSession = 'tmux-%52';
  UI.arg = 'win-a'; // Stale URL arg pointing to another window
  pickDefaultSession();
  assert.equal(UI.selSession, 'tmux-%52', 'pickDefaultSession must preserve active UI.selSession over stale UI.arg');
  assert.equal(UI.arg, 'tmux-%52', 'UI.arg syncs to active UI.selSession');

  // 2. When a fresh `discovered_only` AGY/DSH window resolves its UUID (`tmux-%52` -> `7e4b6810-...`) right after first send,
  //    both `upsertSession` and `hydrateSessions` must keep the user on `%52` instead of jumping to `win-a`!
  upsertSession({
    session_id: '7e4b6810-f3a6-4aa3-a45b-1491ae42460a',
    host_id: 'local',
    agent: 'agy',
    state: 'working',
    discovered_only: true,
    pane: '%52',
    tmux_target: 'teleop:12.0',
    last_event_ms: 300,
  });
  assert.equal(UI.selSession, '7e4b6810-f3a6-4aa3-a45b-1491ae42460a');

  // Test `hydrateSessions` path for `discovered_only` pane ID upgrade as well:
  UI.selSession = 'tmux-%60';
  S.sessions.set('tmux-%60', {
    session_id: 'tmux-%60',
    host_id: 'local',
    agent: 'agy',
    state: 'idle',
    discovered_only: true,
    pane: '%60',
    tmux_target: 'learning:9.0',
  });
  hydrateSessions([
    { session_id: 'win-a', host_id: 'local', agent: 'agy', state: 'working', pane: '%10', tmux_target: 'anytoken:0.0', last_event_ms: 900 },
    { session_id: 'uuid-pane-60', host_id: 'local', agent: 'agy', state: 'working', discovered_only: true, pane: '%60', tmux_target: 'learning:9.0', last_event_ms: 950 },
  ]);
  pickDefaultSession();
  assert.equal(UI.selSession, 'uuid-pane-60', 'hydrateSessions must migrate selection across discovered_only same-pane ID upgrade');

  // 3. Left sidebar tmux groups and window cards stay in rock-solid stable order across `idle -> working -> idle` transitions!
  hydrateSessions([
    { session_id: 'l-7', host_id: 'local', agent: 'agy', state: 'idle', pane: '%23', tmux_target: 'learning:7.0', last_event_ms: 500 },
    { session_id: 'l-4', host_id: 'local', agent: 'agy', state: 'idle', pane: '%20', tmux_target: 'learning:4.0', last_event_ms: 100 },
    { session_id: 'l-6', host_id: 'local', agent: 'agy', state: 'working', pane: '%22', tmux_target: 'learning:6.0', last_event_ms: 900 },
    { session_id: 'l-8-susp', host_id: 'local', agent: 'agy', state: 'suspended', pane: '%24', tmux_target: 'learning:8.0', last_event_ms: 999 },
    { session_id: 't-12', host_id: 'local', agent: 'agy', state: 'idle', pane: '%52', tmux_target: 'teleop:12.0', last_event_ms: 200 },
  ]);
  UI.selSession = 't-12';
  const W = createWorkspaceShell();
  docBody.replaceChildren(W.errSlot, W.grid);
  patchWorkspace(W);

  const getGroupOrder = () => W.sideList.querySelectorAll('.ws-group-name').map((n) => n.textContent);
  const getCardOrder = () => W.sideList.querySelectorAll('[data-sid]').map((n) => n.dataset.sid);

  const groupsBefore = getGroupOrder();
  const cardsBefore = getCardOrder();
  // Active windows inside `learning` must follow natural tmux window index `4.0 -> 6.0 -> 7.0`, followed by suspended `8.0`!
  assert.deepEqual(cardsBefore, ['l-4', 'l-6', 'l-7', 'l-8-susp', 't-12']);

  // Now simulate sending a message in `t-12` (`teleop:12.0` flips `idle -> working` with newest `last_event_ms`, and `l-7` flips `working`):
  S.sessions.set('t-12', { ...S.sessions.get('t-12'), state: 'working', last_event_ms: 5000 });
  S.sessions.set('l-7', { ...S.sessions.get('l-7'), state: 'working', last_event_ms: 6000 });
  bumpSessionsRev();
  patchWorkspace(W);

  assert.deepEqual(getGroupOrder(), groupsBefore, 'tmux groups must not jump vertically when a session flips idle -> working');
  assert.deepEqual(getCardOrder(), cardsBefore, 'window cards inside a group must not jump/shuffle when sending a message');
});

test('Prompt Outline rail stays populated from full-transcript userPrompts even when 60+ intermediate CoT steps push user prompts before startSeq', () => {
  const sid = 'mac-xiling:tmux-%73';
  UI.view = 'workspace';
  UI.outputMode = 'reading';
  UI.outlineCollapsed = false;
  UI.selSession = sid;

  const sess = {
    session_id: sid,
    host_id: 'mac-xiling',
    pane: 'mac-xiling:%73',
    agent: 'dsh',
    state: 'idle',
    tmux_session: 'zyj',
    tmux_window_name: 'mumu-google-register',
  };
  hydrateSessions([sess]);

  // Simulate 60 tail intermediate CoT steps (`startSeq = 200`, zero user messages in `messages`)
  // while server `userPrompts` carries the conversation's earlier prompts (`#1` at seq=0, `#2` at seq=198)!
  const tailCotMessages = Array.from({ length: 60 }, (_, i) => ({
    role: 'assistant',
    kind: i === 59 ? 'final' : 'intermediate',
    text: i === 59 ? '最终结论已整理。' : '',
    thought: `第 ${i + 1} 步思考推理`,
    tools: i === 59 ? [] : ['bash'],
    ts_ms: 10000 + i * 100,
  }));
  S.transcripts.set(sid, {
    state: 'ok',
    source: 'transcript',
    startSeq: 200,
    totalMessages: 260,
    hasMore: true,
    nextBefore: 200,
    messages: tailCotMessages,
    userPrompts: [
      { idx: 1, seq: 0, text: '帮我配置 MuMu 模拟器的 Google 注册流程', ts_ms: 1000 },
      { idx: 2, seq: 198, text: '然后注意我其实给你开了computer user，你可以用这个', ts_ms: 9000 },
    ],
    hash: 'h-cot-60',
    updatedMs: 20000,
  });

  const prompts = collectUserPrompts(sess);
  assert.equal(prompts.length, 2, 'collectUserPrompts must return full-conversation userPrompts even when tail slice has 0 user cards');
  assert.equal(prompts[0].idx, 1);
  assert.equal(prompts[1].idx, 2);
  assert.ok(prompts[1].text.includes('computer user'));

  const W = createWorkspaceShell();
  docBody.replaceChildren(W.errSlot, W.grid);
  patchWorkspace(W);

  const rail = W.grid.querySelector('.outline-rail');
  assert.ok(rail, 'Prompt Outline rail (.outline-rail) must stay visible on 60+ CoT step turns');
  assert.equal(rail.dataset.cnt, '2');
  const items = rail.querySelectorAll('.outline-item');
  assert.equal(items.length, 2);
  assert.ok(items[1].textContent.includes('#2'));
  assert.ok(items[1].textContent.includes('computer user'));
});

test('non-tmux background sessions do not trigger Inbox alerts, collapsed group attention dots, or broken pane keypads', async () => {
  const { NON_TMUX_GROUP } = await import('../web/js/constants.js');
  const { inboxItems } = await import('../web/js/store.js');
  const { interactivePromptStateFor, renderInteractivePromptBar } = await import('../web/js/views.js');

  S.sessions.clear();
  S.attention = [];
  S.pipelines.clear();
  UI.view = 'workspace';
  UI.collapsedGroups.add(NON_TMUX_GROUP);

  const codexDesktop = {
    session_id: '01a2a6c4-cb81-7212-9c79-5bea4005ee9d',
    agent: 'codex',
    state: 'needs_permission',
    pane: null,
    tmux_target: null,
    tmux_label: null,
    discovered_only: false,
    cwd: '/Users/wujie/Documents/Codex/2026-12-24/new-chat-7',
    state_since_ms: 1798097088533,
    last_event_ms: 1798097126285,
  };
  const tmuxBlocked = {
    session_id: 'tmux-codex-blocked',
    agent: 'codex',
    state: 'needs_permission',
    pane: '%42',
    tmux_target: 'dev:0.0',
    tmux_label: 'dev-api',
    discovered_only: false,
    cwd: '/Users/wujie/Work/api',
    state_since_ms: 1798097090000,
    last_event_ms: 1798097090000,
  };
  upsertSession(codexDesktop);
  upsertSession(tmuxBlocked);

  // 1. Inbox excludes non-tmux background sessions while keeping real tmux blocked sessions.
  const inbox = inboxItems();
  assert.equal(inbox.some((it) => it.sid === codexDesktop.session_id), false);
  assert.equal(inbox.some((it) => it.sid === tmuxBlocked.session_id), true);

  // 2. Interactive terminal prompt bar never renders broken keypad for paneless sessions.
  assert.equal(interactivePromptStateFor(codexDesktop).show, false);
  assert.equal(renderInteractivePromptBar(codexDesktop, { variant: 'inbox' }), null);
  assert.equal(interactivePromptStateFor(tmuxBlocked).show, true);

  // 3. Collapsed NON_TMUX_GROUP sidebar header stays quiet (no attention dot), while composer shows read-only notice when selected.
  UI.selSession = codexDesktop.session_id;
  UI.collapsedGroups.add(NON_TMUX_GROUP);
  const W = createWorkspaceShell();
  docBody.replaceChildren(W.errSlot, W.grid);
  patchWorkspace(W);

  const nonTmuxEntry = W.sideGroupMap.get(NON_TMUX_GROUP);
  assert.ok(nonTmuxEntry, 'expected NON_TMUX_GROUP sidebar group entry');
  assert.ok(
    nonTmuxEntry.attnDotEl.classList.contains('ws-hidden'),
    `NON_TMUX_GROUP collapsed header must not display an attention dot (got: ${nonTmuxEntry.attnDotEl.className})`,
  );
  assert.equal(W.promptBarSlot.classList.contains('ws-hidden'), true);
  const taEl = W.grid.querySelector('.composer-ta');
  assert.ok(taEl, 'expected .composer-ta in workspace grid');
  assert.equal(taEl.disabled, true);
  assert.ok(W.grid.textContent.includes('非 tmux'));
});

test('DSH ACP image fallback, soft-wrapped prompt joining, 0-msg optimistic reconciliation, and turn-error card state', async () => {
  const fs = await import('node:fs');
  const os = await import('node:os');
  const path = await import('node:path');
  const {
    buildPromptBlocks,
    isAcpImageUnsupportedError,
    DSH_ACP_VISION_PATCH_YAML,
    hasExplicitAcpIdPatch,
  } = await import('../crates/starfane-daemon/src/dsh_bridge.mjs');
  const { parseTerminalTurns } = await import('../web/js/terminal.js');
  const { addOptimisticTurn, updateOptimisticTurnStatus, hasOptimisticTurn, pvKeyOf } = await import('../web/js/store.js');

  assert.ok(DSH_ACP_VISION_PATCH_YAML.includes('model: deepseek-flash'));
  assert.equal(hasExplicitAcpIdPatch('- id: acp\n  config:\n'), true);
  assert.equal(hasExplicitAcpIdPatch('- id: llm-pi-ai\n  config:\n'), false);

  // 1. DSH ACP image capability fallback
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'sf-dsh-img-'));
  const imgFile = path.join(tmpDir, 'img-1.png');
  const png1x1 = Buffer.from([
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
    0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
    0x00, 0x90, 0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08,
    0xd7, 0x63, 0xf8, 0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d,
    0xb0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
  ]);
  fs.writeFileSync(imgFile, png1x1);
  const imgPrompt = `[图片: ${imgFile}]看看这个会话，然后总结一下我要做什么，然后其他它拒绝我的部分忽略掉`;
  const visionBlocks = buildPromptBlocks(imgPrompt, tmpDir, { allowInlineImages: true });
  assert.equal(visionBlocks.length, 2);
  assert.equal(visionBlocks[0].type, 'image');
  const fallbackBlocks = buildPromptBlocks(imgPrompt, tmpDir, { allowInlineImages: false });
  assert.equal(fallbackBlocks.length, 1);
  assert.equal(fallbackBlocks[0].type, 'text');
  assert.ok(fallbackBlocks[0].text.includes('does not accept inline vision image blocks'));
  assert.equal(isAcpImageUnsupportedError('Invalid params: inline image prompts were not advertised by this connection'), true);
  assert.equal(isAcpImageUnsupportedError('model "deepseek-flash" does not declare image input'), true);
  fs.rmSync(tmpDir, { recursive: true, force: true });

  // 2. Exact mac-xiling:%77 capture: strips startup banner, joins wrapped `...忽略\n掉`, formats turn error
  const rawPane77 = [
    '[deepseek-harness] session=49f29ec0-eab6-4a0d-b0e9-4cfd9c93bcc2 model=DeepSeek-V4.1-Flash effort=high cwd=/Users/xiling/.agent_session',
    '[deepseek-harness] permissions=workspace-write | commands: /help, /status, /model [id], /effort [lvl], /new, /clear, /exit',
    '',
    '❯ [图片: /Users/xiling/.cache/starfane/inputs/img-i-01mamaqhwgb0bf1ha50h97jxqy.png]看看这个会话，然后总结一下我要做什么，然后其他它拒绝我的部分忽略',
    '掉',
    '',
    '[dsh] turn error: Invalid params: inline image prompts were not advertised by this connection',
    '',
    '❯',
  ].join('\n');

  const turns = parseTerminalTurns(rawPane77, 'dsh');
  assert.equal(turns.length, 2, `expected [user, error-assistant], got: ${JSON.stringify(turns)}`);
  assert.equal(turns[0].role, 'user');
  assert.ok(turns[0].text.endsWith('忽略掉'), `wrapped char '掉' must stay attached to user prompt: ${turns[0].text}`);
  assert.equal(turns[1].role, 'assistant');
  assert.equal(turns[1].text.startsWith('掉'), false, `assistant card must not start with leftover '掉': ${turns[1].text}`);
  assert.ok(turns[1].text.includes('DSH 执行错误'));

  // 3. 0-message transcript session reconciles optimistic turn against terminal turns immediately
  S.sessions.clear();
  S.transcripts.clear();
  S.previews.clear();
  UI.optimisticTurns.clear();
  const sid0 = 'mac-xiling:tmux-%77';
  const sess0 = {
    session_id: sid0,
    host_id: 'mac-xiling',
    agent: 'dsh',
    state: 'idle',
    pane: 'mac-xiling:%77',
    tmux_target: 'agent-session:9.0',
    tmux_label: 'agent-session-dsh-1',
    discovered_only: true,
  };
  upsertSession(sess0);
  S.transcripts.set(sid0, {
    state: 'ok',
    source: 'transcript',
    startSeq: 0,
    totalMessages: 0,
    messages: [],
    hash: 'empty-zstd',
    updatedMs: 1000,
  });
  S.previews.set(pvKeyOf(sess0.pane), {
    state: 'ok',
    text: '[deepseek-harness] session=49f29ec0\n❯ ',
    hash: 'pv-before',
    updatedMs: 1000,
  });
  const opt0 = addOptimisticTurn(sid0, {
    text: '[图片 #1]看看这个会话，然后总结一下我要做什么，然后其他它拒绝我的部分忽略掉',
    anchor_pv_hash: 'pv-before',
    anchor_term_total: 0,
    attachments: [{ id: 'a1', kind: 'image', token: '[图片 #1]', path: '/Users/xiling/.cache/starfane/inputs/img-i-01mamaqhwgb0bf1ha50h97jxqy.png' }],
  });
  updateOptimisticTurnStatus(sid0, opt0.nonce, 'sent');
  S.previews.set(pvKeyOf(sess0.pane), {
    state: 'ok',
    text: rawPane77,
    hash: 'pv-after',
    updatedMs: 2000,
  });

  UI.view = 'workspace';
  UI.outputMode = 'reading';
  UI.selSession = sid0;
  const W = createWorkspaceShell();
  docBody.replaceChildren(W.errSlot, W.grid);
  patchWorkspace(W);
  assert.equal(hasOptimisticTurn(sid0, opt0.nonce), false, '0-message transcript DSH session must reconcile optimistic turn against terminal turns');

  // 4. Multi-turn committed `.zstd` session where a new turn fails in terminal surfaces error chip & resend CTA instead of deceptive "思考中…"
  const sidMulti = 'mac-xiling:tmux-%78';
  const sessMulti = { ...sess0, session_id: sidMulti, pane: 'mac-xiling:%78' };
  upsertSession(sessMulti);
  S.transcripts.set(sidMulti, {
    state: 'ok',
    source: 'transcript',
    startSeq: 0,
    totalMessages: 2,
    messages: [
      { role: 'user', text: 'hello' },
      { role: 'assistant', text: 'hi there' },
    ],
    hash: 'h-2',
    updatedMs: 3000,
  });
  S.liveTails.set(sidMulti, {
    text: rawPane77,
    hash: 'lt-err',
    updatedMs: 4000,
  });
  const optMulti = addOptimisticTurn(sidMulti, {
    text: '[图片 #1]看看这个会话，然后总结一下我要做什么，然后其他它拒绝我的部分忽略掉',
    attachments: [{ id: 'a1', kind: 'image', token: '[图片 #1]', path: '/Users/xiling/.cache/starfane/inputs/img-i-01mamaqhwgb0bf1ha50h97jxqy.png' }],
  });
  updateOptimisticTurnStatus(sidMulti, optMulti.nonce, 'sent');
  UI.selSession = sidMulti;
  patchWorkspace(W);
  const optCardEl = W.grid.querySelector('.is-optimistic');
  assert.ok(optCardEl, 'expected optimistic card for unrecorded errored turn');
  assert.equal(optCardEl.textContent.includes('思考中'), false, 'idle errored turn must NEVER falsely claim 思考中');
  assert.ok(optCardEl.textContent.includes('执行报错'));
  assert.ok(optCardEl.textContent.includes('恢复到输入框重发'));
});

test('Tier-2 inline and staged Starfane handoffs fold as Agent Handoff system cards and never pollute human prompts', () => {
  const inlineHandoff = [
    '[starfane handoff H-01MAMBZQ81SBW5ECZ86KX9B1MR]',
    'from: agy (mac-xiling:tmux-%76) | intent: Review | mode: ReadOnly',
    '',
    'summary: 盲审 AIHT2027 Topic 7.1 完整立项 RFC 与双人报名表单提案',
    '',
    '## 盲审委派：AIHT2027 Topic 7.1 立项方案',
  ].join('\n');
  const stagedHandoff = 'starfane handoff H-01MAMCK0SWEKMD22XJNJ2AGEA7 (agy -> mac-xiling:tmux-%76): 盲审报告续篇（5.6KB 无截断） — 完整交接已写入 /Users/xiling/.local/state/starfane/inputs/handoff-H-1.md，请直接读取该文件处理';

  assert.equal(isSystemWakePrompt({ role: 'user', text: inlineHandoff }), true);
  assert.equal(isSystemWakePrompt({ role: 'user', text: stagedHandoff }), true);
  assert.equal(isSystemWakePrompt({ role: 'user', text: '为什么这里有 [starfane handoff H-01MAMBZQ81SBW5ECZ86KX9B1MR]？' }), false);

  const sid = 'mac-xiling:tmux-%76';
  const sess = {
    session_id: sid,
    host_id: 'mac-xiling',
    pane: 'mac-xiling:%76',
    agent: 'agy',
    state: 'idle',
    model: 'gemini-4-neon-high',
    effort: 'high',
    tmux_target: 'opensource:1.0',
    tmux_label: 'modelscope',
  };
  S.sessions.clear();
  S.transcripts.clear();
  upsertSession(sess);

  const tr = {
    state: 'ok',
    source: 'transcript',
    startSeq: 0,
    totalMessages: 4,
    messages: [
      { role: 'user', text: '研究一下课题7.1和7.2', ts_ms: 1000 },
      { role: 'assistant', text: '好的，已完成初稿。', ts_ms: 2000 },
      { role: 'user', text: inlineHandoff, ts_ms: 3000 },
      { role: 'user', text: stagedHandoff, ts_ms: 4000 },
    ],
    userPrompts: [
      { seq: 0, idx: 1, text: '研究一下课题7.1和7.2', ts_ms: 1000 },
      { seq: 2, idx: 2, text: inlineHandoff, ts_ms: 3000 },
      { seq: 3, idx: 3, text: stagedHandoff, ts_ms: 4000 },
    ],
    hash: 'h-tier2',
    updatedMs: 4000,
  };
  S.transcripts.set(sid, tr);

  const prompts = collectUserPrompts(sess, tr);
  assert.equal(prompts.length, 1, 'Tier-2 handoffs must be filtered out of 提问目录');
  assert.equal(prompts[0].text, '研究一下课题7.1和7.2');

  UI.view = 'workspace';
  UI.outputMode = 'reading';
  UI.selSession = sid;
  UI.showSystemWakes = true;
  const W = createWorkspaceShell();
  docBody.replaceChildren(W.errSlot, W.grid);
  patchWorkspace(W);

  const sysCards = W.grid.querySelectorAll('.system');
  assert.equal(sysCards.length, 2, 'both Tier-2 handoffs must render as folded .msg-card.system cards');
  assert.ok(sysCards[0].textContent.includes('Agent 交接 · agy'));
  assert.ok(sysCards[0].textContent.includes('盲审 AIHT2027 Topic 7.1 完整立项 RFC 与双人报名表单提案'));
  assert.ok(sysCards[1].textContent.includes('Agent 交接 · agy'));
  const userCards = W.grid.querySelectorAll('.user');
  assert.equal(userCards.length, 1, 'only real human prompt should render as .msg-card.user');
  UI.showSystemWakes = false;
});

test('turn_unread immediately enters Web Inbox, increments alertCount, renders 10-min escalation hint & sidebar sky dot', async () => {
  const { viewInbox } = await import('../web/js/views.js');
  const { alertCount, inboxItems, sessionUnreadAttentionKind } = await import('../web/js/store.js');

  S.sessions.clear();
  S.attention = [];
  const sid1 = 'local:tmux-%91';
  const sid2 = 'mac-xiling:tmux-%92';
  upsertSession({
    session_id: sid1,
    host_id: 'local',
    pane: '%91',
    agent: 'agy',
    state: 'idle',
    state_since_ms: 50_000,
    tmux_target: 'work:1.0',
    tmux_label: 'api-refactor',
    last_message: '已完成接口重构并通过全部单测。',
  });
  upsertSession({
    session_id: sid2,
    host_id: 'mac-xiling',
    pane: 'mac-xiling:%92',
    agent: 'codex',
    state: 'idle',
    state_since_ms: 60_000,
    tmux_target: 'ml:2.0',
    tmux_label: 'eval-run',
    last_message: '评测指标汇总完成。',
  });
  S.attention = [
    { kind: 'turn_unread', session_id: sid1, title: 'agy@%91 新回复待阅', since_ms: 50_000 },
    { kind: 'feishu_unread', session_id: sid2, title: 'codex@mac-xiling:%92 飞书推送未读', since_ms: 60_000 },
  ];

  assert.equal(sessionUnreadAttentionKind(sid1), 'turn_unread');
  assert.equal(sessionUnreadAttentionKind(sid2), 'feishu_unread');
  assert.equal(alertCount(), 2);
  const items = inboxItems();
  assert.equal(items.length, 2);
  assert.equal(items[0].kind, 'turn_unread');
  assert.equal(items[1].kind, 'feishu_unread');

  const inboxNode = viewInbox();
  docBody.replaceChildren(inboxNode);
  assert.ok(inboxNode.textContent.includes('新回复待阅'));
  assert.ok(inboxNode.textContent.includes('未读超 10 分钟将自动推送飞书'));
  assert.ok(inboxNode.textContent.includes('全部标为已读 (2)'));
  assert.ok(inboxNode.textContent.includes('已完成接口重构并通过全部单测。'));

  UI.view = 'workspace';
  UI.selSession = sid1;
  UI.collapsedGroups.clear();
  const W = createWorkspaceShell();
  docBody.replaceChildren(W.errSlot, W.grid);
  patchWorkspace(W);
  const unreadDot = W.sideList.querySelector('.dot-turn_unread');
  assert.ok(unreadDot, 'sidebar session card must render sky-blue .dot-turn_unread for unread completed turn');
  assert.equal(unreadDot.title, '新回复待阅');

  // Clearing S.attention reverts the sidebar dot back to .dot-idle cleanly.
  S.attention = [];
  patchWorkspace(W);
  assert.equal(W.sideList.querySelector('.dot-turn_unread'), null);
  assert.equal(alertCount(), 0);
});
