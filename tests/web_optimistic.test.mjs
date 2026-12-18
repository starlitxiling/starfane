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
  documentElement: { lang: 'zh-CN', dataset: { lang: 'zh' } },
  querySelector: () => null,
};
globalThis.window = {
  matchMedia: () => ({ matches: false, addEventListener: () => {} }),
};

const store = await import('../web/js/store.js');
const {
  S,
  UI,
  addOptimisticTurn,
  hasOptimisticTurn,
  reconcileOptimisticTurns,
  removeOptimisticTurn,
  setTranscriptEntry,
  updateOptimisticTurnStatus,
} = store;

function resetSession(sid, state = 'working') {
  const existing = UI.optimisticTurns.get(sid) || [];
  for (const item of existing) {
    if (item._expireTimer) clearTimeout(item._expireTimer);
  }
  UI.optimisticTurns.delete(sid);
  S.transcripts.delete(sid);
  S.sessions.set(sid, { session_id: sid, agent: 'codex', state });
}

function makeTranscript(messages, startSeq = 0, extra = {}) {
  const totalMessages = extra.totalMessages ?? (startSeq + messages.length);
  return {
    state: 'ok',
    source: 'transcript',
    startSeq,
    totalMessages,
    hasMore: startSeq > 0,
    autoPollPaused: false,
    latestTotalMessages: null,
    messages,
    ...extra,
  };
}

test('reconciles queued prompt when user turn replaces trailing synthetic pending-tools card at same index', () => {
  const sid = '01a28327-repro';
  resetSession(sid, 'working');

  const committed = [];
  for (let i = 0; i < 25; i++) {
    committed.push(i % 2 === 0
      ? { role: 'user', text: `历史问题 #${i}`, ts_ms: 1797500000000 + i * 1000 }
      : { role: 'assistant', kind: 'intermediate', text: `历史回复 #${i}`, ts_ms: 1797500000500 + i * 1000 });
  }
  // Index 25 is the backend's synthetic trailing_pending_tools_message() (`totalMessages === 26`).
  const pendingToolsCard = { role: 'assistant', text: '', tools: ['exec'], ts_ms: 1797500696444 };
  setTranscriptEntry(sid, makeTranscript([...committed, pendingToolsCard], 0, { totalMessages: 26 }));

  const promptText = '我会用 lark-cli 查你和胡亚华 12 月 16 日的私聊，把测试记录和截图按链路归类，再和今天核过的诊断数据整理成一份本地文档。只提取测试相关内容，不转发私聊。\n这两天的你都看了吧';
  const entry = addOptimisticTurn(sid, {
    nonce: 'opt-repro-1',
    text: promptText,
    created_ms: 1797500823000,
    attachments: [],
  });
  assert.equal(entry.anchor_total, 25, 'anchor_total must exclude trailing synthetic pending-tools card');
  assert.equal(entry.sent_while_working, true);
  updateOptimisticTurnStatus(sid, entry.nonce, 'sent');
  reconcileOptimisticTurns(sid);
  assert.equal(hasOptimisticTurn(sid, entry.nonce), true, 'must stay visible before backend ingests queued turn');

  // Backend clears `pending_tools` and pushes the real user turn at index 25 (`totalMessages` stays 26, then grows).
  const afterIngest = [
    ...committed,
    { role: 'user', text: promptText, ts_ms: 1797500846143 },
    { role: 'assistant', kind: 'intermediate', text: '刚才只查了 12 月 16 日，共 8 条。', ts_ms: 1797500923253 },
    { role: 'assistant', text: '', tools: ['exec'], ts_ms: 1797500924000 },
  ];
  const nextTr = makeTranscript(afterIngest, 0, { totalMessages: afterIngest.length });
  setTranscriptEntry(sid, nextTr);
  reconcileOptimisticTurns(sid, nextTr);

  assert.equal(hasOptimisticTurn(sid, entry.nonce), false, 'optimistic duplicate must reconcile when real turn lands at index 25');
});

test('never falsely matches an earlier identical user prompt ("可以") across distinct turns', () => {
  const sid = 'sid-repeat-short';
  resetSession(sid, 'working');

  const initial = [
    { role: 'user', text: '可以', ts_ms: 1000 },
    { role: 'assistant', kind: 'intermediate', text: '好的，开始执行步骤一', ts_ms: 1500 },
    { role: 'assistant', text: '', tools: ['exec'], ts_ms: 1600 },
  ];
  setTranscriptEntry(sid, makeTranscript(initial, 0, { totalMessages: 3 }));

  const opt = addOptimisticTurn(sid, {
    nonce: 'opt-repeat-2',
    text: '可以',
    created_ms: 2200,
    status: 'sending',
    attachments: [],
  });
  updateOptimisticTurnStatus(sid, opt.nonce, 'sent');

  // Poll arrives before 2nd "可以" is ingested: [0] is the old "可以" (even within 2s window!).
  reconcileOptimisticTurns(sid, S.transcripts.get(sid));
  assert.equal(hasOptimisticTurn(sid, opt.nonce), true, 'must NOT swallow 2nd "可以" against Turn #1');

  // Now 2nd "可以" replaces trailing pending-tools card at index 2.
  const updated = makeTranscript([
    initial[0],
    initial[1],
    { role: 'user', text: '可以', ts_ms: 2600 },
  ], 0, { totalMessages: 3 });
  setTranscriptEntry(sid, updated);
  reconcileOptimisticTurns(sid, updated);
  assert.equal(hasOptimisticTurn(sid, opt.nonce), false, 'must reconcile once 2nd "可以" lands at index 2');
});

test('two queued identical prompts do not both consume the first turn across sequential polls', () => {
  const sid = 'sid-double-queue';
  resetSession(sid, 'working');

  const base = [
    { role: 'user', text: '开始排查', ts_ms: 1000 },
    { role: 'assistant', kind: 'intermediate', text: '正在检查日志', ts_ms: 2000 },
    { role: 'assistant', text: '', tools: ['exec'], ts_ms: 2100 },
  ];
  setTranscriptEntry(sid, makeTranscript(base, 0, { totalMessages: 3 }));

  const optA = addOptimisticTurn(sid, { nonce: 'opt-q-a', text: '继续', created_ms: 3000, status: 'sending', attachments: [] });
  const optB = addOptimisticTurn(sid, { nonce: 'opt-q-b', text: '继续', created_ms: 3500, status: 'sending', attachments: [] });
  updateOptimisticTurnStatus(sid, optA.nonce, 'sent');
  updateOptimisticTurnStatus(sid, optB.nonce, 'sent');

  // Poll 1: only the 1st "继续" has been ingested at index 2; 2nd "继续" is still queued in terminal.
  const poll1 = makeTranscript([
    base[0],
    base[1],
    { role: 'user', text: '继续', ts_ms: 4000 },
    { role: 'assistant', kind: 'intermediate', text: '处理第一条继续', ts_ms: 4500 },
  ], 0, { totalMessages: 4 });
  setTranscriptEntry(sid, poll1);
  reconcileOptimisticTurns(sid, poll1);
  assert.equal(hasOptimisticTurn(sid, optA.nonce), false, 'first queued prompt should reconcile');
  assert.equal(hasOptimisticTurn(sid, optB.nonce), true, 'second queued prompt must stay pending');

  // Poll 2: assistant emits another chunk; 2nd "继续" STILL has not landed.
  const poll2 = makeTranscript([
    ...poll1.messages,
    { role: 'assistant', kind: 'intermediate', text: '仍在处理第一条继续', ts_ms: 5000 },
  ], 0, { totalMessages: 5 });
  setTranscriptEntry(sid, poll2);
  reconcileOptimisticTurns(sid, poll2);
  assert.equal(hasOptimisticTurn(sid, optB.nonce), true, 'second queued prompt must NOT re-consume index 2 on later poll');

  // Poll 3: 2nd "继续" finally lands at index 5.
  const poll3 = makeTranscript([
    ...poll2.messages,
    { role: 'user', text: '继续', ts_ms: 5800 },
  ], 0, { totalMessages: 6 });
  setTranscriptEntry(sid, poll3);
  reconcileOptimisticTurns(sid, poll3);
  assert.equal(hasOptimisticTurn(sid, optB.nonce), false, 'second queued prompt reconciles when its own turn lands');
});

test('ignores starfane wake pointers, unrelated terminal turns, and 1-char substring collisions', () => {
  const sid = 'sid-wake-and-short';
  resetSession(sid, 'working');

  setTranscriptEntry(sid, makeTranscript([
    { role: 'user', text: '初始化', ts_ms: 1000 },
    { role: 'assistant', kind: 'final', text: '请选择方案 1 或 2', ts_ms: 2000 },
  ]));

  const opt = addOptimisticTurn(sid, { nonce: 'opt-one', text: '1', created_ms: 10000, status: 'sending', attachments: [] });
  updateOptimisticTurnStatus(sid, opt.nonce, 'sent');

  // Incoming Starfane wake pointer & unrelated message containing '1' arrive first.
  const withWakeAndOther = makeTranscript([
    { role: 'user', text: '初始化', ts_ms: 1000 },
    { role: 'assistant', kind: 'final', text: '请选择方案 1 或 2', ts_ms: 2000 },
    { role: 'user', text: 'starfane: 【评审通知】新消息（M-01abc），请调用 read_inbox 查看', ts_ms: 10100 },
    { role: 'user', text: '查看 12 月 16 日日志', ts_ms: 10200 },
  ]);
  setTranscriptEntry(sid, withWakeAndOther);
  reconcileOptimisticTurns(sid, withWakeAndOther);
  assert.equal(hasOptimisticTurn(sid, opt.nonce), true, 'neither starfane wake nor "12 月 16 日" may swallow "1"');

  // Exact '1' arrives.
  const withExact = makeTranscript([
    ...withWakeAndOther.messages,
    { role: 'user', text: '1', ts_ms: 10400 },
  ]);
  setTranscriptEntry(sid, withExact);
  reconcileOptimisticTurns(sid, withExact);
  assert.equal(hasOptimisticTurn(sid, opt.nonce), false, 'exact "1" reconciles');
});

test('reconciles paste-*.md pointers, remote staged images with short captions, inline pastes, and truncated AGY turns', () => {
  // 1. Folded paste + 2-char caption spilling to paste-<id>.md without reliable ts_ms (e.g. DSH / clock skew)
  const sidPaste = 'sid-paste-ptr';
  resetSession(sidPaste, 'working');
  setTranscriptEntry(sidPaste, makeTranscript([]));
  const bigSnippet = Array.from({ length: 45 }, (_, i) => `line ${i + 1}: error stack frame`).join('\n');
  const optPaste = addOptimisticTurn(sidPaste, {
    nonce: 'opt-paste',
    text: '看看 [粘贴 #1]',
    created_ms: 50000,
    status: 'sending',
    attachments: [{ id: 'att-1', kind: 'text', token: '[粘贴 #1]', content: bigSnippet }],
  });
  updateOptimisticTurnStatus(sidPaste, optPaste.nonce, 'sent');
  const trPaste = makeTranscript([
    {
      role: 'user',
      text: '请按原文顺序阅读并处理以下输入：/home/ubuntu/.local/state/starfane/inputs/paste-P-01MA1JG6EFQZV.md（共 46 行）',
      ts_ms: undefined,
    },
  ]);
  setTranscriptEntry(sidPaste, trPaste);
  reconcileOptimisticTurns(sidPaste, trPaste);
  assert.equal(hasOptimisticTurn(sidPaste, optPaste.nonce), false, 'paste-*.md pointer must reconcile without timestamp fallback');

  // 2. Remote SSH staged image rewrite + 2-char caption + clock skew
  const sidImg = 'sid-remote-img';
  resetSession(sidImg, 'working');
  setTranscriptEntry(sidImg, makeTranscript([]));
  const optImg = addOptimisticTurn(sidImg, {
    nonce: 'opt-img',
    text: '[图片 #1] 看下',
    created_ms: 50000,
    status: 'sending',
    attachments: [{
      id: 'att-2',
      kind: 'image',
      token: '[图片 #1]',
      path: '/Users/wujie/.local/state/starfane/inputs/img-i-01ma1pph44tkgj80718dq90jjp.png',
    }],
  });
  updateOptimisticTurnStatus(sidImg, optImg.nonce, 'sent');
  const trImg = makeTranscript([
    {
      role: 'user',
      text: '[图片: /Users/xiling/.local/state/starfane/inputs/img-i-01ma1pph44tkgj80718dq90jjp.png]看下',
      ts_ms: 30000, // 20s remote clock skew
    },
  ]);
  setTranscriptEntry(sidImg, trImg);
  reconcileOptimisticTurns(sidImg, trImg);
  assert.equal(hasOptimisticTurn(sidImg, optImg.nonce), false, 'remote staged image + short caption must reconcile');

  // 3. Short inline paste ("好 [粘贴 #1]" -> "好 x = 1")
  const sidInline = 'sid-inline-paste';
  resetSession(sidInline, 'working');
  setTranscriptEntry(sidInline, makeTranscript([]));
  const optInline = addOptimisticTurn(sidInline, {
    nonce: 'opt-inline',
    text: '好 [粘贴 #1]',
    created_ms: 50000,
    status: 'sending',
    attachments: [{ id: 'att-3', kind: 'text', token: '[粘贴 #1]', content: 'x = 1' }],
  });
  updateOptimisticTurnStatus(sidInline, optInline.nonce, 'sent');
  const trInline = makeTranscript([{ role: 'user', text: '好 x = 1' }]);
  setTranscriptEntry(sidInline, trInline);
  reconcileOptimisticTurns(sidInline, trInline);
  assert.equal(hasOptimisticTurn(sidInline, optInline.nonce), false, 'short inline-expanded paste must reconcile');

  // 4. Unhydrated AGY compact transcript (`<truncated ...>`)
  const sidAgy = 'sid-agy-trunc';
  resetSession(sidAgy, 'working');
  setTranscriptEntry(sidAgy, makeTranscript([]));
  const fullPrompt = '请检查 crates/starfane-daemon/src/core/transcript.rs 中 trailing_pending_tools_message 对 total_messages 的影响并补齐单测';
  const optAgy = addOptimisticTurn(sidAgy, {
    nonce: 'opt-agy',
    text: fullPrompt,
    created_ms: 50000,
    status: 'sending',
    attachments: [],
  });
  updateOptimisticTurnStatus(sidAgy, optAgy.nonce, 'sent');
  const trAgy = makeTranscript([
    { role: 'user', text: `${fullPrompt.slice(0, 5)}...<truncated 180 bytes>`, ts_ms: 50200 },
  ]);
  setTranscriptEntry(sidAgy, trAgy);
  reconcileOptimisticTurns(sidAgy, trAgy);
  assert.equal(hasOptimisticTurn(sidAgy, optAgy.nonce), false, 'unhydrated AGY <truncated ...> turn must reconcile');

  // 5. Middle-truncated AGY turn (`prefix <truncated N bytes> suffix`)
  const optAgyMid = addOptimisticTurn(sidAgy, {
    nonce: 'opt-agy-mid',
    text: fullPrompt,
    created_ms: 51000,
    attachments: [],
  });
  updateOptimisticTurnStatus(sidAgy, optAgyMid.nonce, 'sent');
  const trAgyMid = makeTranscript([
    ...trAgy.messages,
    { role: 'user', text: `${fullPrompt.slice(0, 12)}\n<truncated 120 bytes>\n${fullPrompt.slice(-8)}`, ts_ms: 51200 },
  ]);
  setTranscriptEntry(sidAgy, trAgyMid);
  reconcileOptimisticTurns(sidAgy, trAgyMid);
  assert.equal(hasOptimisticTurn(sidAgy, optAgyMid.nonce), false, 'middle-truncated AGY turn must reconcile');
});

test('handles autoPollPaused unpause, CLI rewind shrink, and terminal-markdown fallback reconciliation', () => {
  // 1. Paused expanded history unpauses on send and reconciles when fresh tail loads
  const sidPaused = 'sid-paused';
  resetSession(sidPaused, 'working');
  const oldMsgs = Array.from({ length: 70 }, (_, i) => ({
    role: i % 2 === 0 ? 'user' : 'assistant',
    text: i === 10 ? '继续推进' : `msg-${i}`,
    ts_ms: 1000 + i * 100,
  }));
  setTranscriptEntry(sidPaused, makeTranscript(oldMsgs, 0, {
    totalMessages: 70,
    autoPollPaused: true,
    latestTotalMessages: 120,
  }));
  const optPaused = addOptimisticTurn(sidPaused, {
    nonce: 'opt-paused',
    text: '继续推进',
    created_ms: 90000,
    status: 'sending',
    attachments: [],
  });
  updateOptimisticTurnStatus(sidPaused, optPaused.nonce, 'sent');
  assert.equal(S.transcripts.get(sidPaused)?.autoPollPaused, false, 'sending must unpause autoPollPaused transcript');
  reconcileOptimisticTurns(sidPaused, S.transcripts.get(sidPaused));
  assert.equal(hasOptimisticTurn(sidPaused, optPaused.nonce), true, 'must not match stale msg-10 from older window');

  // Fresh tail loads where unseen slot 119 was pending-tools replaced by our new user turn at absSeq 119.
  const freshTail = Array.from({ length: 60 }, (_, i) => (i === 59
    ? { role: 'user', text: '继续推进', ts_ms: 90500 }
    : { role: 'assistant', kind: 'intermediate', text: `tail-${60 + i}`, ts_ms: 50000 + i * 100 }));
  const nextTailTr = makeTranscript(freshTail, 60, { totalMessages: 120 });
  setTranscriptEntry(sidPaused, nextTailTr);
  reconcileOptimisticTurns(sidPaused, nextTailTr);
  assert.equal(hasOptimisticTurn(sidPaused, optPaused.nonce), false, 'must reconcile once fresh tail at 119 arrives');

  // 2. CLI rewind truncating committed turns below anchor_total
  const sidRewind = 'sid-rewind';
  resetSession(sidRewind, 'working');
  const preRewind = Array.from({ length: 8 }, (_, i) => ({
    role: i % 2 === 0 ? 'user' : 'assistant',
    text: `old-${i}`,
    ts_ms: 1000 + i * 500,
  }));
  setTranscriptEntry(sidRewind, makeTranscript(preRewind, 0, { totalMessages: 8 }));
  const optRw = addOptimisticTurn(sidRewind, {
    nonce: 'opt-rw',
    text: '回退后的新指令',
    created_ms: 20000,
    status: 'sending',
    attachments: [],
  });
  updateOptimisticTurnStatus(sidRewind, optRw.nonce, 'sent');
  const postRewind = makeTranscript([
    ...preRewind.slice(0, 4),
    { role: 'user', text: '回退后的新指令', ts_ms: 20300 },
  ], 0, { totalMessages: 5 });
  setTranscriptEntry(sidRewind, postRewind);
  reconcileOptimisticTurns(sidRewind, postRewind);
  assert.equal(hasOptimisticTurn(sidRewind, optRw.nonce), false, 'must reconcile post-rewind turn even when total shrank');

  // 3. Terminal-Markdown fallback (`source: 'terminal'`)
  const sidTerm = 'sid-term-fallback';
  resetSession(sidTerm, 'working');
  const optTerm = addOptimisticTurn(sidTerm, {
    nonce: 'opt-term',
    text: '终端回退消息',
    created_ms: 30000,
    anchor_pv_hash: 'pv-h0',
    anchor_term_total: 2,
    status: 'sending',
    attachments: [],
  });
  updateOptimisticTurnStatus(sidTerm, optTerm.nonce, 'sent');
  reconcileOptimisticTurns(sidTerm, {
    state: 'ok',
    source: 'terminal',
    pvHash: 'pv-h0',
    startSeq: 0,
    totalMessages: 2,
    messages: [
      { role: 'user', text: '终端回退消息' },
      { role: 'assistant', text: '旧回复' },
    ],
  });
  assert.equal(hasOptimisticTurn(sidTerm, optTerm.nonce), true, 'unchanged pvHash must not reconcile terminal fallback');

  reconcileOptimisticTurns(sidTerm, {
    state: 'ok',
    source: 'terminal',
    pvHash: 'pv-h1',
    startSeq: 0,
    totalMessages: 3,
    messages: [
      { role: 'user', text: '旧问题' },
      { role: 'assistant', text: '旧回复' },
      { role: 'user', text: '终端回退消息' },
    ],
  });
  assert.equal(hasOptimisticTurn(sidTerm, optTerm.nonce), false, 'updated pvHash + new terminal user turn reconciles');

  // 4. Idle TUI-swallowed slash command (`/compact`) clears on post-send assistant response or fast 6s idle expiry,
  //    while a Working-state queued slash command waits for turn completion instead of prematurely clearing on current turn's output.
  const sidSlashWork = 'sid-slash-working';
  resetSession(sidSlashWork, 'working');
  setTranscriptEntry(sidSlashWork, makeTranscript([
    { role: 'user', text: '长任务', ts_ms: 1000 },
    { role: 'assistant', kind: 'intermediate', text: '处理中', ts_ms: 2000 },
  ]));
  const optSlashWork = addOptimisticTurn(sidSlashWork, {
    nonce: 'opt-slash-w',
    text: '/compact',
    created_ms: 5000,
    attachments: [],
  });
  updateOptimisticTurnStatus(sidSlashWork, optSlashWork.nonce, 'sent');
  const trDuringWork = makeTranscript([
    { role: 'user', text: '长任务', ts_ms: 1000 },
    { role: 'assistant', kind: 'intermediate', text: '处理中', ts_ms: 2000 },
    { role: 'assistant', kind: 'intermediate', text: '当前轮的新输出', ts_ms: 5500 },
  ]);
  setTranscriptEntry(sidSlashWork, trDuringWork);
  reconcileOptimisticTurns(sidSlashWork, trDuringWork);
  assert.equal(hasOptimisticTurn(sidSlashWork, optSlashWork.nonce), true, 'queued slash command while working must not clear on current turn output');
  removeOptimisticTurn(sidSlashWork, optSlashWork.nonce);

  const sidSlashIdle = 'sid-slash-idle';
  resetSession(sidSlashIdle, 'idle');
  setTranscriptEntry(sidSlashIdle, makeTranscript([
    { role: 'user', text: '之前的问题', ts_ms: 1000 },
    { role: 'assistant', kind: 'final', text: '之前的回答', ts_ms: 2000 },
  ]));
  const optSlashIdle = addOptimisticTurn(sidSlashIdle, {
    nonce: 'opt-slash-i',
    text: '/compact',
    created_ms: 8000,
    attachments: [],
  });
  updateOptimisticTurnStatus(sidSlashIdle, optSlashIdle.nonce, 'sent');
  const trAfterIdleSlash = makeTranscript([
    { role: 'user', text: '之前的问题', ts_ms: 1000 },
    { role: 'assistant', kind: 'final', text: '之前的回答', ts_ms: 2000 },
    { role: 'assistant', kind: 'final', text: 'Context compacted.', ts_ms: 8400 },
  ]);
  setTranscriptEntry(sidSlashIdle, trAfterIdleSlash);
  reconcileOptimisticTurns(sidSlashIdle, trAfterIdleSlash);
  assert.equal(hasOptimisticTurn(sidSlashIdle, optSlashIdle.nonce), false, 'idle slash command clears when post-send response turn arrives');
});
