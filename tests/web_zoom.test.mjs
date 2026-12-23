import assert from 'node:assert/strict';
import test from 'node:test';

const memStorage = () => {
  const m = new Map();
  return {
    getItem: (k) => (m.has(k) ? m.get(k) : null),
    setItem: (k, v) => { m.set(k, String(v)); },
    removeItem: (k) => { m.delete(k); },
    clear: () => { m.clear(); },
  };
};

globalThis.localStorage = memStorage();
globalThis.sessionStorage = memStorage();

const cssVars = new Map();
globalThis.document = {
  hidden: false,
  documentElement: {
    lang: 'zh-CN',
    dataset: { lang: 'zh' },
    style: {
      setProperty: (k, v) => { cssVars.set(k, String(v)); },
      getPropertyValue: (k) => cssVars.get(k) || '',
      removeProperty: (k) => { cssVars.delete(k); },
    },
  },
  querySelector: () => null,
};

globalThis.window = {
  screen: { width: 2560, height: 1440 },
  devicePixelRatio: 2,
  location: { search: '', hash: '#/workspace' },
  matchMedia: () => ({ matches: false, addEventListener: () => {} }),
};

const store = await import('../web/js/store.js');
const {
  INTERCEPT_ZOOM_KEYS_KEY,
  S,
  SCREEN_ZOOM_KEY_PREFIX,
  WINDOW_ZOOM_DEFAULT,
  WINDOW_ZOOM_MAX,
  WINDOW_ZOOM_MIN,
  WINDOW_ZOOM_SESSION_KEY,
  clampWindowZoom,
  computeScreenZoomKey,
  createWindowZoomWheelHandler,
  formatWindowZoomToast,
  handleWindowZoomKeydown,
  initWindowZoom,
  resetWindowZoom,
  sessionHoverFullTitle,
  sessionWindowTitle,
  setInterceptZoomKeys,
  setWindowZoom,
  stepWindowZoom,
  windowZoomFactor,
} = store;

const terminal = await import('../web/js/terminal.js');
const { registerXtermInstance, syncTerminalZoom } = terminal;

function swapSessionStorage(nextSession) {
  globalThis.sessionStorage = nextSession;
}

function setMonitor(width, height, dpr) {
  globalThis.window.screen = { width, height };
  globalThis.window.devicePixelRatio = dpr;
}

test('clampWindowZoom enforces 70..160 range, 5% step grid, and safe fallbacks for null/empty', () => {
  assert.equal(clampWindowZoom(null), 100);
  assert.equal(clampWindowZoom(undefined), 100);
  assert.equal(clampWindowZoom(''), 100);
  assert.equal(clampWindowZoom('   '), 100);
  assert.equal(clampWindowZoom(false), 100);
  assert.equal(clampWindowZoom('abc', 115), 115);
  assert.equal(clampWindowZoom(20), WINDOW_ZOOM_MIN);
  assert.equal(clampWindowZoom(69), WINDOW_ZOOM_MIN);
  assert.equal(clampWindowZoom(70), 70);
  assert.equal(clampWindowZoom(112), 110);
  assert.equal(clampWindowZoom(113), 115);
  assert.equal(clampWindowZoom(160), WINDOW_ZOOM_MAX);
  assert.equal(clampWindowZoom(220), WINDOW_ZOOM_MAX);
});

test('per-window sessionStorage isolation across shared localStorage + dual-monitor screenKey smart defaults', () => {
  globalThis.localStorage.clear();
  const tabASession = memStorage();
  const tabBSession = memStorage();

  // Monitor A (4K HiDPI: 2560x1440@200) opens Tab A -> defaults to 100%, scales to 125%
  setMonitor(2560, 1440, 2);
  assert.equal(computeScreenZoomKey(), '2560x1440@200');
  swapSessionStorage(tabASession);
  assert.equal(initWindowZoom({ search: '' }), 100);
  assert.equal(tabASession.getItem(WINDOW_ZOOM_SESSION_KEY), '100');

  setWindowZoom(125);
  assert.equal(S.windowZoom, 125);
  assert.equal(windowZoomFactor(), 1.25);
  assert.equal(cssVars.get('--sf-ui-zoom'), '1.25');
  assert.equal(tabASession.getItem(WINDOW_ZOOM_SESSION_KEY), '125');
  assert.equal(globalThis.localStorage.getItem(`${SCREEN_ZOOM_KEY_PREFIX}2560x1440@200`), '125');

  // Monitor B (1080p 1x: 1920x1080@100) opens Tab B -> independent 100%, scales to 85%
  setMonitor(1920, 1080, 1);
  assert.equal(computeScreenZoomKey(), '1920x1080@100');
  swapSessionStorage(tabBSession);
  assert.equal(initWindowZoom({ search: '' }), 100);
  setWindowZoom(85);
  assert.equal(tabBSession.getItem(WINDOW_ZOOM_SESSION_KEY), '85');
  assert.equal(globalThis.localStorage.getItem(`${SCREEN_ZOOM_KEY_PREFIX}1920x1080@100`), '85');

  // Reloading Tab A on Monitor A stays strictly at 125% (untouched by Tab B!)
  setMonitor(2560, 1440, 2);
  swapSessionStorage(tabASession);
  assert.equal(initWindowZoom({ search: '' }), 125);
  assert.equal(S.windowZoom, 125);

  // Even if two open windows are on the SAME monitor (1920x1080@100), existing Tab A keeps 125% while new Tab C inherits Monitor B's 85%
  setMonitor(1920, 1080, 1);
  swapSessionStorage(tabASession);
  assert.equal(initWindowZoom({ search: '' }), 125, 'existing window sessionStorage wins over screenKey default');

  const tabCSession = memStorage();
  swapSessionStorage(tabCSession);
  assert.equal(initWindowZoom({ search: '' }), 85, 'brand-new tab on Monitor B inherits Monitor B screenKey zoom');
  assert.equal(tabCSession.getItem(WINDOW_ZOOM_SESSION_KEY), '85');
});

test('?zoom=<70..160> URL query parameter overrides initial load and clamps safely', () => {
  globalThis.localStorage.clear();
  setMonitor(1440, 900, 2);
  const tabSession = memStorage();
  tabSession.setItem(WINDOW_ZOOM_SESSION_KEY, '95');
  swapSessionStorage(tabSession);

  assert.equal(initWindowZoom({ search: '?zoom=135' }), 135);
  assert.equal(tabSession.getItem(WINDOW_ZOOM_SESSION_KEY), '135');
  assert.equal(globalThis.localStorage.getItem(`${SCREEN_ZOOM_KEY_PREFIX}1440x900@200`), '135');

  assert.equal(initWindowZoom({ search: '?zoom=999' }), 160);
  assert.equal(initWindowZoom({ search: '?zoom=10' }), 70);
});

test('Ctrl/Cmd + =, -, 0 and Numpad shortcuts step ±5%, clamp 70..160, reset 100%, and honor interceptZoomKeys', () => {
  globalThis.localStorage.clear();
  const tabSession = memStorage();
  swapSessionStorage(tabSession);
  setMonitor(1440, 900, 2);
  initWindowZoom({ search: '' });
  setInterceptZoomKeys(true);

  const toasts = [];
  const fireKey = (props) => {
    let prevented = false;
    const handled = handleWindowZoomKeydown({
      ctrlKey: false,
      metaKey: false,
      altKey: false,
      shiftKey: false,
      isComposing: false,
      key: '',
      code: '',
      preventDefault: () => { prevented = true; },
      ...props,
    }, {
      onZoomChange: (next) => toasts.push(formatWindowZoomToast(next)),
    });
    return { handled, prevented, zoom: S.windowZoom };
  };

  // 4x Ctrl+= -> 120%
  for (let i = 0; i < 4; i++) {
    const res = fireKey({ ctrlKey: true, key: '=', code: 'Equal' });
    assert.equal(res.handled, true);
    assert.equal(res.prevented, true);
  }
  assert.equal(S.windowZoom, 120);
  assert.match(toasts.at(-1), /120%/);

  // Cmd+Shift++ (macOS Cmd + '+') -> 125%
  assert.equal(fireKey({ metaKey: true, shiftKey: true, key: '+', code: 'Equal' }).zoom, 125);
  // NumpadAdd -> 130%
  assert.equal(fireKey({ ctrlKey: true, key: '+', code: 'NumpadAdd' }).zoom, 130);

  // Clamp ceiling at 160%
  for (let i = 0; i < 12; i++) fireKey({ ctrlKey: true, key: '=' });
  assert.equal(S.windowZoom, WINDOW_ZOOM_MAX);

  // Ctrl+Shift+0 must NOT reset (reserved by OS/apps)
  const shiftZero = fireKey({ ctrlKey: true, shiftKey: true, key: ')', code: 'Digit0' });
  assert.equal(shiftZero.handled, false);
  assert.equal(shiftZero.prevented, false);
  assert.equal(S.windowZoom, 160);

  // Ctrl+0 resets to 100%
  const resetRes = fireKey({ ctrlKey: true, key: '0', code: 'Digit0' });
  assert.equal(resetRes.handled, true);
  assert.equal(resetRes.prevented, true);
  assert.equal(S.windowZoom, WINDOW_ZOOM_DEFAULT);

  // 3x Ctrl+- -> 85%, then clamp floor at 70%
  for (let i = 0; i < 3; i++) fireKey({ ctrlKey: true, key: '-', code: 'Minus' });
  assert.equal(S.windowZoom, 85);
  for (let i = 0; i < 10; i++) fireKey({ ctrlKey: true, key: '-', code: 'NumpadSubtract' });
  assert.equal(S.windowZoom, WINDOW_ZOOM_MIN);

  // Alt modifier ignored
  assert.equal(fireKey({ ctrlKey: true, altKey: true, key: '=' }).handled, false);

  // Turning off S.interceptZoomKeys disables interception and persists '0'
  setInterceptZoomKeys(false);
  assert.equal(globalThis.localStorage.getItem(INTERCEPT_ZOOM_KEYS_KEY), '0');
  const whileOff = fireKey({ ctrlKey: true, key: '0', code: 'Digit0' });
  assert.equal(whileOff.handled, false);
  assert.equal(whileOff.prevented, false);
  assert.equal(S.windowZoom, 70);

  setInterceptZoomKeys(true);
  assert.equal(globalThis.localStorage.getItem(INTERCEPT_ZOOM_KEYS_KEY), '1');
});

test('Ctrl+Wheel accumulates deltaY smoothly across trackpad ticks and steps ±5% without leaking browser zoom', () => {
  resetWindowZoom();
  setInterceptZoomKeys(true);
  const steps = [];
  const onWheel = createWindowZoomWheelHandler({
    threshold: 40,
    onZoomChange: (next) => steps.push(next),
  });

  // Plain scroll without ctrlKey is untouched
  let prevented = false;
  assert.equal(onWheel({ ctrlKey: false, deltaY: -100, timeStamp: 100, preventDefault: () => { prevented = true; } }), false);
  assert.equal(prevented, false);
  assert.equal(S.windowZoom, 100);

  // Smooth pinch-in / scroll-up ticks (-15, -15, -15 -> -45 <= -40 -> +5% to 105%)
  for (const [idx, dy] of [-15, -15, -15].entries()) {
    let p = false;
    assert.equal(onWheel({ ctrlKey: true, deltaY: dy, deltaMode: 0, timeStamp: 200 + idx * 16, preventDefault: () => { p = true; } }), true);
    assert.equal(p, true, 'every Ctrl+Wheel event must preventDefault even before threshold');
  }
  assert.equal(S.windowZoom, 105);
  assert.deepEqual(steps, [105]);

  // Discrete mouse wheel notch down (+120 -> -5% back to 100%, single step per notch)
  onWheel({ ctrlKey: true, deltaY: 120, deltaMode: 0, timeStamp: 300, preventDefault: () => {} });
  assert.equal(S.windowZoom, 100);
  assert.deepEqual(steps, [105, 100]);
});

test('terminal.js syncTerminalZoom scales registered xterm instances and invokes FitAddon.fit()', () => {
  let fitCalls = 0;
  const fakeTerm = { options: { fontSize: 13 } };
  const fakeFit = { fit: () => { fitCalls++; } };
  setWindowZoom(100);
  const unregister = registerXtermInstance({ term: fakeTerm, fitAddon: fakeFit, baseFontSize: 13 });
  assert.equal(fakeTerm.options.fontSize, 13);
  assert.equal(fitCalls, 1);

  const r125 = syncTerminalZoom(125);
  assert.equal(r125.xtermCount, 1);
  assert.equal(fakeTerm.options.fontSize, Math.round(13 * 1.25));
  assert.equal(fitCalls, 2);

  stepWindowZoom(-6); // 100 -> 70
  syncTerminalZoom(S.windowZoom);
  assert.equal(fakeTerm.options.fontSize, 10, 'clamped to minimum 10px for readability');
  unregister();
});

test('sessionWindowTitle shows only tmux window name while sessionHoverFullTitle preserves full qualified session-window label', () => {
  // 1. Hyphenated tmux session name (`agent-session:2.0` -> `codex-1`)
  const sHyphen = {
    session_id: 'sid-1',
    agent: 'codex',
    pane: '%12',
    tmux_target: 'agent-session:2.0',
    tmux_label: 'agent-session-codex-1',
  };
  assert.equal(sessionWindowTitle(sHyphen), 'codex-1');
  assert.equal(sessionHoverFullTitle(sHyphen), 'starfane · agent-session-codex-1');

  // 2. Normal tmux session (`learning:6.0` -> `workflow`)
  const sLearn = {
    session_id: 'sid-2',
    agent: 'claude',
    pane: '%9',
    tmux_target: 'learning:6.0',
    tmux_label: 'learning-workflow',
  };
  assert.equal(sessionWindowTitle(sLearn), 'workflow');
  assert.equal(sessionHoverFullTitle(sLearn), 'starfane · learning-workflow');

  // 3. Auto-spawned `starfane-sessions` (`starfane-sessions:2.0` -> `trro-debug`, no duplicate `starfane · `)
  const sAuto = {
    session_id: 'sid-3',
    agent: 'agy',
    pane: '%5',
    tmux_target: 'starfane-sessions:2.0',
    tmux_label: 'starfane-sessions-trro-debug',
  };
  assert.equal(sessionWindowTitle(sAuto), 'trro-debug');
  assert.equal(sessionHoverFullTitle(sAuto), 'starfane-sessions-trro-debug');

  // 4. Window name repeating session prefix (`prome:1.0`, `prome-prome-debug` -> strips once -> `prome-debug`)
  const sRepeat = {
    session_id: 'sid-4',
    agent: 'codex',
    pane: '%3',
    tmux_target: 'prome:1.0',
    tmux_label: 'prome-prome-debug',
  };
  assert.equal(sessionWindowTitle(sRepeat), 'prome-debug');
  assert.equal(sessionHoverFullTitle(sRepeat), 'starfane · prome-prome-debug');

  // 5. Suspended session (`pane: null`, `tmux_target` still populated) & remote host prefix
  const sSuspRemote = {
    session_id: 'sid-5',
    host_id: 'mac-xiling',
    agent: 'agy',
    pane: null,
    tmux_target: 'mac-xiling:starfane-sessions:0.0',
    tmux_label: 'mac-xiling:starfane-sessions-review',
  };
  assert.equal(sessionWindowTitle(sSuspRemote), 'review');
  assert.equal(sessionHoverFullTitle(sSuspRemote), 'starfane · mac-xiling:starfane-sessions-review');

  // 6. Non-tmux DSH desktop session (`pane: null`, `tmux_target: null`, `tmux_label: 'dsh-c7227cfc'`)
  const sDsh = {
    session_id: 'sid-6',
    agent: 'dsh',
    pane: null,
    tmux_target: null,
    tmux_label: 'dsh-c7227cfc',
  };
  assert.equal(sessionWindowTitle(sDsh), 'dsh-c7227cfc');
  assert.equal(sessionHoverFullTitle(sDsh), 'starfane · dsh-c7227cfc');

  // 7. Zellij session (`zj:work/1`, `work-editor`) & empty window name (`learning`, `learning:0.0`)
  const sZellij = {
    session_id: 'sid-7',
    agent: 'claude',
    pane: 'zj:work/1',
    tmux_target: 'zj:work/1',
    tmux_label: 'work-editor',
  };
  assert.equal(sessionWindowTitle(sZellij), 'editor');

  const sEmptyWin = {
    session_id: 'sid-8',
    agent: 'codex',
    pane: '%1',
    tmux_target: 'learning:0.0',
    tmux_label: 'learning',
  };
  assert.equal(sessionWindowTitle(sEmptyWin), 'learning');
});
