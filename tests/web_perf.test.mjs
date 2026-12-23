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
globalThis.document = {
  hidden: false,
  documentElement: {
    lang: 'zh-CN',
    dataset: { lang: 'zh' },
    style: { setProperty() {}, getPropertyValue() { return ''; }, removeProperty() {} },
  },
  querySelector: () => null,
  querySelectorAll: () => [],
  createElement: () => ({
    className: '',
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    dataset: {},
    style: {},
    setAttribute() {},
    getAttribute: () => null,
    appendChild() {},
    replaceChildren() {},
    remove() {},
  }),
  getElementById: () => null,
  addEventListener() {},
};
globalThis.window = {
  screen: { width: 1440, height: 900 },
  devicePixelRatio: 2,
  location: { search: '', hash: '#/workspace', reload() {} },
  matchMedia: () => ({ matches: false, addEventListener() {} }),
  addEventListener() {},
};
globalThis.EventSource = class {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSED = 2;
  constructor() { this.readyState = 2; }
  close() {}
};

const { NON_TMUX_GROUP } = await import('../web/js/constants.js');
const store = await import('../web/js/store.js');
const {
  APP,
  S,
  UI,
  bumpSessionsRev,
  getSplitWindowKeys,
  isAutoSpawnedSession,
  tmuxGroupOf,
  visibleSubagentsOf,
} = store;

const api = await import('../web/js/api.js');
const {
  compactAgyDbApi,
  invalidateTranscriptEtag,
  loadTranscript,
  markPendingRewindHandoff,
  rolloverExecuteApi,
  rolloverPrepareApi,
  rolloverRefineApi,
  sessionsDiffSig,
  syncStateSilent,
} = api;

// Stub APP callbacks to avoid DOM side-effects
APP.schedule = () => {};
APP.schedulePassive = () => {};
APP.rerender = () => {};
APP.updateOutputClock = () => {};
APP.notifyOutputUpdated = () => {};
APP.patchTelemetryStrip = () => {};

function resetState() {
  S.loaded = true;
  S.authNeeded = false;
  S.conn = 'live';
  S.sessions = new Map();
  S.hosts = new Map([['local', { id: 'local', display_name: 'Local', status: 'online' }]]);
  S.transcripts = new Map();
  S.agyDbSizes = new Map();
  S.autoCompactAgyOnIdle = new Set();
  S.autoSpawnedIds = new Set();
  UI.busy = new Set();
  UI.showEnded = false;
  UI.selSession = null;
  bumpSessionsRev();
}

function makeHeaders(map = {}) {
  const lower = Object.fromEntries(Object.entries(map).map(([k, v]) => [k.toLowerCase(), v]));
  return { get: (k) => lower[String(k).toLowerCase()] ?? null };
}

test('sessionsDiffSig is order-independent, detects rollover mutations, and avoids XOR cancellation', () => {
  const a = {
    session_id: 's1',
    host_id: 'local',
    state: 'idle',
    tmux_label: 'learning-workflow',
    rollover_from: '',
    rollover_to: '',
  };
  const b = {
    session_id: 's2',
    host_id: 'local',
    state: 'working',
    tmux_label: 'learning-docs',
    rollover_from: 's0',
    rollover_to: '',
  };

  const mapAB = new Map([['s1', a], ['s2', b]]);
  const mapBA = new Map([['s2', b], ['s1', a]]);
  assert.equal(sessionsDiffSig(mapAB), sessionsDiffSig(mapBA));

  const aRolled = { ...a, rollover_to: 's3' };
  const mapRolled = new Map([['s1', aRolled], ['s2', b]]);
  assert.notEqual(sessionsDiffSig(mapAB), sessionsDiffSig(mapRolled));

  const aFrom = { ...a, rollover_from: 's_prev' };
  assert.notEqual(sessionsDiffSig(mapAB), sessionsDiffSig(new Map([['s1', aFrom], ['s2', b]])));

  // Two identical records must differ from empty map (sum + mix prevent XOR cancellation)
  const dup = { session_id: 'dup', host_id: 'local', state: 'idle' };
  assert.notEqual(sessionsDiffSig(new Map()), sessionsDiffSig(new Map([['1', dup], ['2', dup]])));
});

test('tmuxGroupOf retains group for pane-less suspended sessions and matches active host groups', () => {
  resetState();
  const activeLocal = {
    session_id: 'act-1',
    host_id: 'local',
    state: 'idle',
    pane: '%1',
    tmux_target: 'learning:1.0',
    tmux_label: 'learning-main',
  };
  const suspLocal = {
    session_id: 'susp-1',
    host_id: 'local',
    state: 'suspended',
    pane: '',
    tmux_target: null,
    tmux_label: 'learning-workflow',
    rollover_to: 'new-1',
  };
  const activeRemote = {
    session_id: 'act-r',
    host_id: 'mac-xiling',
    state: 'idle',
    pane: 'mac-xiling:%5',
    tmux_target: 'my-proj:2.0',
    tmux_label: 'mac-xiling:my-proj-api',
  };
  const suspRemote = {
    session_id: 'susp-r',
    host_id: 'mac-xiling',
    state: 'suspended',
    pane: null,
    tmux_target: null,
    tmux_label: 'mac-xiling:my-proj-worker',
  };
  const suspRemoteFallback = {
    session_id: 'susp-rf',
    host_id: 'mac-xiling',
    state: 'suspended',
    pane: null,
    tmux_target: null,
    tmux_label: 'mac-xiling:solo-task',
  };
  const activePrefixed = {
    session_id: 'act-p',
    host_id: 'box2',
    state: 'idle',
    pane: 'box2:%9',
    tmux_target: 'box2:alpha:1.0',
    tmux_label: 'box2:alpha-dev',
  };
  const suspPrefixed = {
    session_id: 'susp-p',
    host_id: 'box2',
    state: 'suspended',
    pane: null,
    tmux_target: null,
    tmux_label: 'box2:alpha-old',
  };
  const suspNoLabel = {
    session_id: 'susp-empty',
    host_id: 'local',
    state: 'suspended',
    pane: null,
    tmux_label: '',
  };

  S.sessions = new Map([
    ['act-1', activeLocal],
    ['susp-1', suspLocal],
    ['act-r', activeRemote],
    ['susp-r', suspRemote],
    ['susp-rf', suspRemoteFallback],
    ['act-p', activePrefixed],
    ['susp-p', suspPrefixed],
    ['susp-empty', suspNoLabel],
  ]);

  assert.equal(tmuxGroupOf(suspLocal), 'learning');
  assert.equal(tmuxGroupOf(suspRemote), 'my-proj');
  assert.equal(tmuxGroupOf(suspRemoteFallback), 'mac-xiling:solo');
  assert.equal(tmuxGroupOf(suspPrefixed), 'box2:alpha');
  assert.equal(tmuxGroupOf(suspNoLabel), NON_TMUX_GROUP);

  // Rolled-over sessions must never be classified as auto-spawned
  S.autoSpawnedIds.add('susp-1');
  assert.equal(isAutoSpawnedSession(suspLocal), false);
  const autoOther = { session_id: 'auto-1', host_id: 'local', state: 'idle', pane: '%2', tmux_target: 'starfane-sessions:1.0' };
  assert.equal(isAutoSpawnedSession(autoOther), true);
  assert.equal(isAutoSpawnedSession({ ...autoOther, rollover_to: 'next-1' }), false);
});

test('getDerivedSessions memoizes visibleSubagentsOf and splitWindowKeys', () => {
  resetState();
  S.sessions = new Map([
    ['p1', { session_id: 'p1', host_id: 'local', state: 'idle', pane: '%1', tmux_target: 'work:1.0' }],
    ['p2', { session_id: 'p2', host_id: 'local', state: 'idle', pane: '%2', tmux_target: 'work:1.1' }],
    ['sub-ok', { session_id: 'sub-ok', is_subagent: true, parent_session_id: 'p1', state: 'working' }],
    ['sub-end', { session_id: 'sub-end', is_subagent: true, parent_session_id: 'p1', state: 'ended' }],
  ]);
  bumpSessionsRev();

  const vis1 = visibleSubagentsOf('p1');
  const vis2 = visibleSubagentsOf('p1');
  assert.equal(vis1.length, 1);
  assert.equal(vis1[0].session_id, 'sub-ok');
  assert.equal(vis1, vis2); // cached array reference

  const split1 = getSplitWindowKeys();
  assert.equal(split1.has('local|work:1'), true);
  assert.equal(split1, getSplitWindowKeys());

  UI.showEnded = true;
  const visWithEnded = visibleSubagentsOf('p1');
  assert.equal(visWithEnded.length, 2);
});

test('ETag/304 short-circuits syncStateSilent and loadTranscript without JSON.parse', async () => {
  resetState();
  const calls = [];
  let stateJsonCalls = 0;
  let trJsonCalls = 0;
  const origFetch = globalThis.fetch;

  globalThis.fetch = async (url, init = {}) => {
    calls.push({ url, headers: init.headers || {} });
    if (url === '/api/state') {
      if (init.headers?.['If-None-Match'] === 'W/"state-v1"') {
        return {
          status: 304,
          ok: false,
          headers: makeHeaders({ etag: 'W/"state-v1"' }),
          json: async () => {
            stateJsonCalls++;
            throw new Error('json() must not be called on 304');
          },
        };
      }
      return {
        status: 200,
        ok: true,
        headers: makeHeaders({ etag: 'W/"state-v1"' }),
        json: async () => {
          stateJsonCalls++;
          return {
            ok: true,
            data: {
              sessions: [{ session_id: 's1', host_id: 'local', state: 'idle', agent: 'agy' }],
              hosts: [{ id: 'local', display_name: 'Local', status: 'online' }],
              pipelines: [],
              attention: [],
            },
          };
        },
      };
    }
    if (url.startsWith('/api/sessions/s1/transcript')) {
      if (init.headers?.['If-None-Match'] === 'W/"tr-v1"') {
        return {
          status: 304,
          ok: false,
          headers: makeHeaders({ etag: 'W/"tr-v1"' }),
          json: async () => {
            trJsonCalls++;
            throw new Error('json() must not be called on 304');
          },
        };
      }
      return {
        status: 200,
        ok: true,
        headers: makeHeaders({ etag: 'W/"tr-v1"' }),
        json: async () => {
          trJsonCalls++;
          return {
            ok: true,
            data: {
              source: 'transcript',
              messages: [{ role: 'user', text: 'hi' }],
              total_messages: 1,
              start_seq: 0,
              has_more: false,
            },
          };
        },
      };
    }
    if (url === '/api/tmux/backups/status') {
      return { status: 200, ok: true, headers: makeHeaders(), json: async () => ({ ok: true, data: {} }) };
    }
    throw new Error(`Unexpected fetch: ${url}`);
  };

  try {
    await syncStateSilent();
    assert.equal(stateJsonCalls, 1);
    await syncStateSilent();
    assert.equal(stateJsonCalls, 1); // 304 short-circuited
    assert.equal(calls.at(-1).headers['If-None-Match'], 'W/"state-v1"');

    // Wait for any fire-and-forget active load triggered by syncStateSilent to settle
    await new Promise((resolve) => setTimeout(resolve, 10));
    trJsonCalls = 0;
    invalidateTranscriptEtag('s1');
    S.transcripts.delete('s1');

    // First non-silent load primes transcript + ETag
    await loadTranscript('s1', { silent: false });
    assert.equal(trJsonCalls, 1);

    // Silent poll sends If-None-Match and short-circuits on 304
    await loadTranscript('s1', { silent: true });
    assert.equal(trJsonCalls, 1);
    assert.equal(calls.at(-1).headers['If-None-Match'], 'W/"tr-v1"');

    // Invalidating transcript ETag clears If-None-Match on next request
    invalidateTranscriptEtag('s1');
    await loadTranscript('s1', { silent: true });
    assert.equal(trJsonCalls, 2);
    assert.equal(calls.at(-1).headers['If-None-Match'], undefined);

    // force: true bypasses ETag
    await loadTranscript('s1', { silent: true, force: true });
    assert.equal(trJsonCalls, 3);
    assert.equal(calls.at(-1).headers['If-None-Match'], undefined);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test('compactAgyDbApi toggles autoCompactAgyOnIdle on working, compacts & resumes on idle, and preserves 409 error', async () => {
  resetState();
  const origFetch = globalThis.fetch;
  let compactCalls = 0;

  S.sessions.set('agy-1', { session_id: 'agy-1', host_id: 'local', agent: 'agy', state: 'working' });
  S.agyDbSizes.set('agy-1', 407 * 1024 * 1024);

  globalThis.fetch = async (url) => {
    if (url === '/api/sessions/agy-1/compact-db') {
      compactCalls++;
      if (compactCalls === 1) {
        return {
          status: 200,
          ok: true,
          headers: makeHeaders(),
          json: async () => ({
            ok: true,
            data: {
              before_bytes: 407 * 1024 * 1024,
              after_bytes: 120 * 1024 * 1024,
              resumed: true,
            },
          }),
        };
      }
      return {
        status: 409,
        ok: false,
        headers: makeHeaders(),
        json: async () => ({
          ok: false,
          error: { code: 'conflict', message: 'session busy' },
        }),
      };
    }
    if (url === '/api/state') {
      return {
        status: 200,
        ok: true,
        headers: makeHeaders(),
        json: async () => ({
          ok: true,
          data: {
            sessions: [{ session_id: 'agy-1', host_id: 'local', agent: 'agy', state: 'idle' }],
            hosts: [{ id: 'local', display_name: 'Local', status: 'online' }],
            pipelines: [],
            attention: [],
          },
        }),
      };
    }
    if (url === '/api/tmux/backups/status') {
      return { status: 200, ok: true, headers: makeHeaders(), json: async () => ({ ok: true, data: {} }) };
    }
    throw new Error(`Unexpected fetch: ${url}`);
  };

  try {
    // 1. Working -> toggles autoCompactAgyOnIdle ON without calling API and repaints telemetry strip immediately
    const patchedSids = [];
    const origPatch = APP.patchTelemetryStrip;
    APP.patchTelemetryStrip = (id) => { patchedSids.push(id); };
    const r1 = await compactAgyDbApi('agy-1');
    assert.deepEqual(r1, { scheduled: true });
    assert.equal(S.autoCompactAgyOnIdle.has('agy-1'), true);
    assert.equal(compactCalls, 0);
    assert.deepEqual(patchedSids, ['agy-1']);

    // 2. Toggle OFF
    const r2 = await compactAgyDbApi('agy-1');
    assert.deepEqual(r2, { scheduled: false });
    assert.equal(S.autoCompactAgyOnIdle.has('agy-1'), false);
    assert.equal(compactCalls, 0);
    assert.deepEqual(patchedSids, ['agy-1', 'agy-1']);
    APP.patchTelemetryStrip = origPatch;

    // 3. Schedule again and trigger via syncStateSilent working -> idle transition
    await compactAgyDbApi('agy-1');
    assert.equal(S.autoCompactAgyOnIdle.has('agy-1'), true);
    await syncStateSilent();
    await new Promise((resolve) => setTimeout(resolve, 10));
    assert.equal(S.autoCompactAgyOnIdle.has('agy-1'), false);
    assert.equal(compactCalls, 1);
    assert.equal(S.agyDbSizes.get('agy-1'), 120 * 1024 * 1024);

    // 4. 409 Conflict does not overwrite size with fake success
    const r409 = await compactAgyDbApi('agy-1');
    assert.equal(r409, undefined);
    assert.equal(compactCalls, 2);
    assert.equal(S.agyDbSizes.get('agy-1'), 120 * 1024 * 1024);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test('rollover API helpers hit expected endpoints and pass AbortSignal', async () => {
  const seen = [];
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (url, init = {}) => {
    seen.push({ url, method: init.method, body: init.body, hasSignal: Boolean(init.signal) });
    return {
      status: 200,
      ok: true,
      headers: makeHeaders(),
      json: async () => ({ ok: true, data: { ok: true } }),
    };
  };
  try {
    assert.equal(typeof markPendingRewindHandoff, 'function');
    await rolloverPrepareApi('s/1');
    const ctl = new AbortController();
    await rolloverRefineApi('s/1', { focus: 'auth' }, { signal: ctl.signal });
    await rolloverExecuteApi('s/1', { mode: 'inplace', brief: 'hi' });

    assert.equal(seen[0].url, '/api/sessions/s%2F1/rollover/prepare');
    assert.equal(seen[0].method, 'POST');
    assert.equal(seen[0].body, '{}');

    assert.equal(seen[1].url, '/api/sessions/s%2F1/rollover/refine');
    assert.equal(seen[1].hasSignal, true);
    assert.equal(JSON.parse(seen[1].body).focus, 'auth');

    assert.equal(seen[2].url, '/api/sessions/s%2F1/rollover');
    assert.equal(JSON.parse(seen[2].body).mode, 'inplace');
  } finally {
    globalThis.fetch = origFetch;
  }
});
