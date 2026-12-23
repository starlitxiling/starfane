// starfane web console — top navigation bar & multi-channel notification mute popover
import { INDEFINITE_MUTE_MS, VIEWS, isIndefiniteMute, notifierKindLabel, viewLabel } from './constants.js';
import { L, getLang } from './i18n.js';
import {
  $,
  ago,
  btn,
  defaultMuteTimeStr,
  dur,
  fmtTokens,
  h,
  isFin,
  muteRemain,
  muteUntilLabel,
  span,
  timeStrToUntilMs,
  toast,
  tomorrowAt9Ms,
} from './dom.js';
import { act, connectSSE, dismissDiskAlertApi, loadNotifiers, loadQuotaCache, loadUsage, muteNotifiersApi, pollHealth, reloadForUpdate, suspendSessionApi, testNotifierApi } from './api.js';
import { openNetOverlayModal } from './net_overlay.js';
import { openMobilePairModal, qrMiniIcon } from './pairing.js';
import {
  APP,
  S,
  UI,
  WINDOW_ZOOM_DEFAULT,
  activeChannelMuteIds,
  alertCount,
  allPipelines,
  applyNotifiersSnapshot,
  applyTheme,
  channelMuteUntil,
  connState,
  effectiveMuteUntil,
  formatWindowZoomToast,
  globalMuted,
  hostDisplayName,
  isFinished,
  mutedChannelCount,
  notifiersDiffSig,
  resetWindowZoom,
  resolvedTheme,
  rootSessions,
  setMute,
  systemTheme,
  toggleTheme,
} from './store.js';

const KIND_CLASS_SET = new Set(['feishu', 'telegram', 'discord', 'slack', 'wecom', 'qq', 'webhook', 'macos']);
const SVG_NS = 'http://www.w3.org/2000/svg';

function svgNode(tag, attrs = {}, kids = []) {
  const el = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v != null) el.setAttribute(k, String(v));
  }
  for (const c of kids) if (c) el.appendChild(c);
  return el;
}

function themeModeIcon(mode) {
  const base = {
    class: 'top-theme-ico',
    viewBox: '0 0 24 24',
    width: '15',
    height: '15',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.9',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  };
  if (mode === 'auto') {
    return svgNode('svg', base, [
      svgNode('rect', { x: 2.5, y: 4, width: 19, height: 12.5, rx: 2.2 }),
      svgNode('path', { d: 'M8 20h8M12 16.5V20' }),
    ]);
  }
  if (mode === 'dark') {
    return svgNode('svg', base, [
      svgNode('path', { d: 'M20.5 14.5A8.5 8.5 0 0 1 9.5 3.5a8.5 8.5 0 1 0 11 11z' }),
    ]);
  }
  return svgNode('svg', base, [
    svgNode('circle', { cx: 12, cy: 12, r: 4 }),
    svgNode('path', { d: 'M12 2.5v2M12 19.5v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2.5 12h2M19.5 12h2M4.93 19.07l1.41-1.41M17.66 6.34l1.41-1.41' }),
  ]);
}

function bellIcon(muted = false) {
  const base = {
    class: 'top-bell-ico',
    viewBox: '0 0 24 24',
    width: '15',
    height: '15',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.9',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  };
  const nodes = [
    svgNode('path', { d: 'M18 8a6 6 0 0 0-12 0c0 7-3 9-3 9h18s-3-2-3-9' }),
    svgNode('path', { d: 'M10.3 21a1.94 1.94 0 0 0 3.4 0' }),
  ];
  if (muted) nodes.push(svgNode('line', { x1: 3, y1: 3, x2: 21, y2: 21 }));
  return svgNode('svg', base, nodes);
}

function netBridgeIcon() {
  return svgNode('svg', {
    class: 'top-net-ico',
    viewBox: '0 0 24 24',
    width: '14',
    height: '14',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.9',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    svgNode('circle', { cx: 12, cy: 12, r: 9 }),
    svgNode('path', { d: 'M3.6 9h16.8M3.6 15h16.8' }),
    svgNode('path', { d: 'M12 3a14.5 14.5 0 0 0 0 18M12 3a14.5 14.5 0 0 1 0 18' }),
  ]);
}

function zoomScaleIcon() {
  return svgNode('svg', {
    class: 'top-zoom-ico',
    viewBox: '0 0 24 24',
    width: '14',
    height: '14',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.9',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  }, [
    svgNode('circle', { cx: 11, cy: 11, r: 7 }),
    svgNode('path', { d: 'M21 21l-4.35-4.35M8 11h6M11 8v6' }),
  ]);
}

export function showWindowZoomToast(z = S.windowZoom) {
  const box = $('#toasts');
  const prev = box?.querySelector?.('[data-toast-slot="window-zoom"]');
  if (prev) prev.remove();
  toast(formatWindowZoomToast(z), 'ok', { durationMs: 1500 });
  const latest = box?.lastElementChild;
  if (latest) latest.setAttribute('data-toast-slot', 'window-zoom');
}

function mobileTabIcon(v) {
  const base = {
    class: 'mnav-ico',
    viewBox: '0 0 24 24',
    width: '19',
    height: '19',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.85',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  };
  if (v === 'workspace') {
    return svgNode('svg', base, [
      svgNode('rect', { x: 3, y: 4, width: 18, height: 15, rx: 3 }),
      svgNode('path', { d: 'M8 9.5L11 12L8 14.5' }),
      svgNode('line', { x1: 13, y1: 14.5, x2: 16.5, y2: 14.5 }),
    ]);
  }
  if (v === 'inbox') {
    return svgNode('svg', base, [
      svgNode('path', { d: 'M3.5 13L5.5 5.5H18.5L20.5 13V18.5A1.5 1.5 0 0 1 19 20H5A1.5 1.5 0 0 1 3.5 18.5V13Z' }),
      svgNode('path', { d: 'M3.5 13H8.5L10 15.5H14L15.5 13H20.5' }),
    ]);
  }
  if (v === 'pipelines') {
    return svgNode('svg', base, [
      svgNode('rect', { x: 3, y: 4.5, width: 5.5, height: 5.5, rx: 1.5 }),
      svgNode('rect', { x: 15.5, y: 4.5, width: 5.5, height: 5.5, rx: 1.5 }),
      svgNode('rect', { x: 9.25, y: 14, width: 5.5, height: 5.5, rx: 1.5 }),
      svgNode('path', { d: 'M8.5 7.25H15.5' }),
      svgNode('path', { d: 'M5.75 10V12.25A4.5 4.5 0 0 0 9.25 16.75' }),
      svgNode('path', { d: 'M18.25 10V12.25A4.5 4.5 0 0 1 14.75 16.75' }),
    ]);
  }
  if (v === 'memory') {
    return svgNode('svg', base, [
      svgNode('path', { d: 'M4.5 5.5A2.5 2.5 0 0 1 7 3h12.5v16.5H7A2.5 2.5 0 0 0 4.5 22z' }),
      svgNode('path', { d: 'M4.5 19.5A2.5 2.5 0 0 1 7 17h12.5' }),
      svgNode('path', { d: 'M9 8.5h6M9 12h4' }),
    ]);
  }
  return svgNode('svg', base, [
    svgNode('path', { d: 'M12 3L19 6V11.5C19 16 16 19.2 12 21C8 19.2 5 16 5 11.5V6L12 3Z' }),
    svgNode('path', { d: 'M9 12L11 14L15.5 9.5' }),
  ]);
}

function mobileViewLabel(v) {
  return {
    workspace: L('会话', 'Workspace'),
    inbox: L('待处理', 'Inbox'),
    pipelines: L('流水线', 'Pipelines'),
    reviews: L('评审', 'Reviews'),
    memory: L('记忆', 'Memory'),
  }[v] || viewLabel(v);
}

function safeKindClass(kind) {
  const k = String(kind || '').toLowerCase();
  return KIND_CLASS_SET.has(k) ? k : 'webhook';
}

function muteToastText(target, until) {
  const isAll = !target || target === 'all';
  if (!until) {
    return isAll
      ? L('已恢复全部渠道通知', 'All notification channels resumed')
      : L(`已恢复渠道 ${target} 通知`, `Notifications resumed for ${target}`);
  }
  if (isIndefiniteMute(until)) {
    return isAll
      ? L('已禁用全部通知渠道（直到手动开启，Web 不受影响）', 'All notification channels disabled until manually re-enabled (Web unaffected)')
      : L(`已禁用渠道 ${target}（直到手动开启，Web 不受影响）`, `Channel ${target} disabled until manually re-enabled (Web unaffected)`);
  }
  const untilStr = muteUntilLabel(until);
  return isAll
    ? L(`全部通知已静音（至 ${untilStr}，Web 不受影响）`, `All notifications muted (until ${untilStr}; Web unaffected)`)
    : L(`渠道 ${target} 已静音（至 ${untilStr}，Web 不受影响）`, `Channel ${target} muted (until ${untilStr}; Web unaffected)`);
}

export function applyMuteRemote(payload, fallbackUntil = 0, opts = {}) {
  const target = String(payload?.target || 'all').trim() || 'all';
  const busyKey = opts.busyKey || 'mute';
  return act(busyKey, async () => {
    const r = await muteNotifiersApi({
      target,
      ...(payload?.indefinite ? { indefinite: true } : {}),
      ...(payload?.minutes !== undefined ? { minutes: payload.minutes } : {}),
      ...(payload?.until_ms !== undefined ? { until_ms: payload.until_ms } : {}),
    });
    if (r && typeof r === 'object') {
      applyNotifiersSnapshot(r);
    }
    let resolvedUntil = 0;
    if (typeof r?.muted_until_ms === 'number') {
      resolvedUntil = r.muted_until_ms;
    } else if (r?.muted_until_ms === null) {
      resolvedUntil = 0;
    } else if (target === 'all') {
      resolvedUntil = typeof r?.global_mute_until_ms === 'number'
        ? r.global_mute_until_ms
        : (r?.global_mute_until_ms === null
          ? 0
          : (typeof r?.feishu_muted_until_ms === 'number'
            ? r.feishu_muted_until_ms
            : (r?.feishu_muted_until_ms === null ? 0 : fallbackUntil)));
      if (!Object.prototype.hasOwnProperty.call(r || {}, 'global_mute_until_ms')) {
        setMute(resolvedUntil);
      }
    } else {
      resolvedUntil = channelMuteUntil(target) || fallbackUntil;
    }
    return { target, until: resolvedUntil };
  }, ({ target: t, until }) => muteToastText(t, until));
}

function sendChannelTest(ch) {
  const busyKey = `notify-test:${ch.id}`;
  const kindLbl = notifierKindLabel(ch.kind);
  return act(
    busyKey,
    () => testNotifierApi(ch.id, L('starfane Web 控制台测试通知', 'starfane Web Console test notification')),
    () => L(`已向 ${ch.id}（${kindLbl}）发送测试通知`, `Test notification sent to ${ch.id} (${kindLbl})`),
  );
}

function buildChannelRow(ch, { isGlobal, now }) {
  const ownUntil = channelMuteUntil(ch.id, now);
  const effUntil = effectiveMuteUntil(ch.id, now);
  const isMuted = effUntil > 0;
  const ownIndef = isIndefiniteMute(ownUntil);
  const globalIndef = isGlobal && isIndefiniteMute(S.muteUntil);
  const effIndef = isIndefiniteMute(effUntil);
  const kindLbl = notifierKindLabel(ch.kind);
  const kindCls = safeKindClass(ch.kind);

  let statusLine;
  if (globalIndef) {
    statusLine = L('已全局禁用（直到手动开启）', 'Globally disabled (until re-enabled)');
  } else if (isGlobal && ownIndef) {
    statusLine = L('全局静音 · 单渠道已禁用', 'Global mute · Channel disabled');
  } else if (isGlobal && ownUntil > S.muteUntil) {
    statusLine = L(`全局静音 · 单渠道至 ${muteUntilLabel(ownUntil)}`, `Global mute · Channel until ${muteUntilLabel(ownUntil)}`);
  } else if (isGlobal) {
    statusLine = L(`已全局静音至 ${muteUntilLabel(S.muteUntil)}`, `Globally muted until ${muteUntilLabel(S.muteUntil)}`);
  } else if (ownIndef) {
    statusLine = L('已禁用（直到手动开启）', 'Disabled (until re-enabled)');
  } else if (ownUntil > 0) {
    statusLine = L(`静音至 ${muteUntilLabel(ownUntil)}（${muteRemain(ownUntil)}）`, `Muted until ${muteUntilLabel(ownUntil)} (${muteRemain(ownUntil)})`);
  } else {
    statusLine = L('开启', 'Active');
  }

  const toggleBtn = ownUntil > 0
    ? (!isGlobal || ownIndef)
      ? btn(ownIndef ? L('开启', 'Enable') : L('取消静音', 'Unmute'), {
        cls: 'xs ghost mute-ch-unmute',
        busyKey: `mute:${ch.id}`,
        title: ownIndef ? L(`重新开启 ${ch.id} 通知`, `Re-enable ${ch.id}`) : L(`恢复 ${ch.id} 通知`, `Unmute ${ch.id}`),
        onclick: () => applyMuteRemote({ target: ch.id, minutes: 0 }, 0, { busyKey: `mute:${ch.id}` }),
      })
      : null
    : (!isGlobal
      ? btn(L('禁用', 'Disable'), {
        cls: 'xs ghost mute-ch-disable',
        busyKey: `mute:${ch.id}`,
        title: L(`禁用 ${ch.id} 直到手动开启`, `Disable ${ch.id} until manually re-enabled`),
        onclick: () => applyMuteRemote({ target: ch.id, indefinite: true }, INDEFINITE_MUTE_MS, { busyKey: `mute:${ch.id}` }),
      })
      : null);

  const testBtn = btn(L('测试', 'Test'), {
    cls: 'xs mute-ch-test',
    busyKey: `notify-test:${ch.id}`,
    title: L(`向 ${ch.id} 发送测试通知`, `Send test notification to ${ch.id}`),
    onclick: () => sendChannelTest(ch),
  });

  const itemCls = effIndef ? 'mute-ch-item is-disabled' : (isMuted ? 'mute-ch-item is-muted' : 'mute-ch-item');
  const dotCls = effIndef ? 'dot dot-idle' : (isMuted ? 'dot dot-needs_permission' : 'dot dot-live');

  return h('div', { class: itemCls },
    h('div', { class: 'mute-ch-main' },
      h('div', { class: 'mute-ch-top' },
        h('i', { class: dotCls }),
        h('span', { class: 'mute-ch-id trunc', title: ch.id }, ch.id),
        span(`tag mute-kind mute-kind-${kindCls}`, kindLbl)),
      h('div', { class: 'mute-ch-state tabular' }, statusLine)),
    h('div', { class: 'mute-ch-acts' }, toggleBtn, testBtn));
}

const FEISHU_CONSUMER_ORDER = new Map([
  ['im.message.receive_v1', 0],
  ['card.action.trigger', 1],
]);

function feishuConsumerLabel(key) {
  if (key === 'im.message.receive_v1') return L('消息监听', 'Messages');
  if (key === 'card.action.trigger') return L('卡片回调', 'Callbacks');
  return String(key || L('未知通道', 'Unknown'));
}

function feishuConsumerStatusMeta(status) {
  switch (status) {
    case 'connected':
      return { dot: 'dot-live', cls: 'is-ok', label: L('在线', 'Connected') };
    case 'reconnecting':
      return { dot: 'dot-needs_permission', cls: 'is-warn', label: L('重连中', 'Reconnecting') };
    case 'starting':
      return { dot: 'dot-needs_permission', cls: 'is-warn', label: L('启动中', 'Starting') };
    case 'stopped':
      return { dot: 'dot-error', cls: 'is-err', label: L('已停止', 'Stopped') };
    default:
      return { dot: 'dot-idle', cls: 'is-muted', label: String(status || L('未知', 'Unknown')) };
  }
}

function feishuEventKindDesc(kind) {
  return {
    send_card: L('发送卡片', 'Send card'),
    reply_card: L('回复卡片', 'Reply card'),
    patch_card: L('原地更新卡片', 'Patch card'),
    callback: L('卡片回调处理', 'Card callback'),
    download_resource: L('下载媒体附件', 'Download media'),
    upload_file: L('上传文件', 'Upload file'),
    create_doc: L('创建云文档', 'Create cloud doc'),
  }[kind] || String(kind || 'event');
}

function refreshFeishuDiagnostics(e) {
  e?.stopPropagation?.();
  if (UI.busy.has('feishu-diag')) return;
  UI.busy.add('feishu-diag');
  APP.rerender();
  const started = Date.now();
  loadNotifiers({ silent: true }).finally(() => {
    const finish = () => {
      UI.busy.delete('feishu-diag');
      APP.schedule();
    };
    const elapsed = Date.now() - started;
    if (elapsed < 180) setTimeout(finish, 180 - elapsed);
    else finish();
  });
}

function buildFeishuDiagSection(diag) {
  if (!diag || !diag.enabled) return null;

  const consumers = [...(Array.isArray(diag.consumers) ? diag.consumers : [])].sort((a, b) => {
    const ka = String(a?.key || '');
    const kb = String(b?.key || '');
    const oa = FEISHU_CONSUMER_ORDER.has(ka) ? FEISHU_CONSUMER_ORDER.get(ka) : 99;
    const ob = FEISHU_CONSUMER_ORDER.has(kb) ? FEISHU_CONSUMER_ORDER.get(kb) : 99;
    return oa - ob || ka.localeCompare(kb);
  });
  const events = Array.isArray(diag.recent_events) ? diag.recent_events : [];
  const latestEvents = [...events].reverse().slice(0, 6);
  const totalSent = Number(diag.total_sent || 0);
  const totalErrors = Number(diag.total_errors || 0);
  const avgMs = isFin(diag.avg_latency_ms) ? Math.round(diag.avg_latency_ms) : null;
  const hasConsumerErr = consumers.some((c) => c?.status === 'stopped' || Boolean(c?.last_error));
  const hasConsumerWarn = consumers.some((c) => c?.status && c.status !== 'connected');
  const pillTone = (hasConsumerErr || (totalErrors > 0 && totalSent === 0))
    ? 'is-err'
    : (totalErrors > 0 || hasConsumerWarn ? 'is-warn' : 'is-ok');
  const pillDot = pillTone === 'is-err' ? 'dot-error' : pillTone === 'is-warn' ? 'dot-needs_permission' : 'dot-live';
  const avgTxt = avgMs != null ? `${avgMs}ms` : '—';
  const summaryText = L(
    `总投递 ${totalSent} · 异常 ${totalErrors} · 均耗 ${avgTxt}`,
    `Sent ${totalSent} · Err ${totalErrors} · Avg ${avgTxt}`,
  );

  const consumerRows = consumers.length > 0
    ? h('div', { class: 'feishu-diag-cons' }, consumers.map((c) => {
      const key = String(c?.key || '');
      const st = feishuConsumerStatusMeta(c?.status);
      const pulseMs = c?.last_heartbeat_ms || c?.last_event_ms || c?.ready_ms || c?.started_ms || 0;
      const pulseTxt = pulseMs ? ago(pulseMs) : '—';
      const evCnt = Number(c?.event_count || 0);
      const restarts = Number(c?.restart_count || 0);
      const lastErr = String(c?.last_error || '').trim();
      const tipParts = [key];
      if (c?.pid) tipParts.push(`PID ${c.pid}`);
      if (c?.last_heartbeat_ms) tipParts.push(L(`心跳 ${ago(c.last_heartbeat_ms)}`, `HB ${ago(c.last_heartbeat_ms)}`));
      if (c?.last_event_ms) tipParts.push(L(`最近事件 ${ago(c.last_event_ms)}`, `Last event ${ago(c.last_event_ms)}`));
      if (restarts > 0) tipParts.push(L(`重启 ${restarts} 次`, `${restarts} restart(s)`));
      if (lastErr) tipParts.push(lastErr);

      return h('div', {
        class: `feishu-diag-cons-item${lastErr || c?.status === 'stopped' ? ' is-err' : ''}`,
        title: tipParts.join(' · '),
      },
      h('div', { class: 'feishu-diag-cons-row' },
        h('div', { class: 'feishu-diag-cons-left' },
          h('i', { class: `dot ${st.dot}` }),
          span('feishu-diag-cons-name', feishuConsumerLabel(key)),
          span(`feishu-diag-cons-status ${st.cls}`, st.label)),
        h('div', { class: 'feishu-diag-cons-meta tabular' },
          span('feishu-diag-cons-time', pulseTxt),
          span('tag tabular feishu-diag-evcnt', `#${evCnt}`),
          restarts > 0 ? span('tag tabular feishu-diag-restarts', `↺${restarts}`) : null)),
      lastErr ? h('div', { class: 'feishu-diag-cons-err trunc', title: lastErr }, lastErr) : null);
    }))
    : h('div', { class: 'feishu-diag-cons-empty' }, L('监听进程初始化中…', 'Consumers initializing…'));

  const detailsEl = h('details', {
    class: 'feishu-diag-details',
    open: Boolean(UI.feishuDiagOpen),
    onclick: (e) => e.stopPropagation(),
    ontoggle: (e) => {
      e.stopPropagation();
      UI.feishuDiagOpen = Boolean(e.currentTarget?.open);
    },
  },
  h('summary', {
    class: 'feishu-diag-summary',
    onclick: (e) => e.stopPropagation(),
  }, L(`近期投递与回调 (${events.length})`, `Recent events (${events.length})`)),
  latestEvents.length > 0
    ? h('div', { class: 'feishu-diag-ev-list' }, latestEvents.map((ev) => {
      const ok = ev?.ok !== false;
      const kind = String(ev?.kind || 'event');
      const msgText = String(ev?.error || ev?.detail || '').trim();
      const latTxt = isFin(ev?.latency_ms) ? `${Math.round(ev.latency_ms)}ms` : '—';
      const timeTxt = ev?.ts_ms ? ago(ev.ts_ms) : '—';
      const evTip = [feishuEventKindDesc(kind), latTxt, timeTxt, msgText].filter(Boolean).join(' · ');
      return h('div', { class: `feishu-diag-ev${ok ? '' : ' is-err'}`, title: evTip },
        h('div', { class: 'feishu-diag-ev-top' },
          h('i', { class: `dot ${ok ? 'dot-live' : 'dot-error'}` }),
          span('feishu-diag-ev-kind trunc', kind),
          span('feishu-diag-ev-lat tabular', latTxt),
          span('feishu-diag-ev-time tabular', timeTxt)),
        msgText ? h('div', { class: `feishu-diag-ev-msg trunc${ev?.error ? ' is-err' : ''}`, title: msgText }, msgText) : null);
    }))
    : h('div', { class: 'feishu-diag-ev-empty' }, L('暂无近期投递或回调记录', 'No recent delivery or callback samples yet')));

  return h('div', { class: 'feishu-diag' },
    h('div', { class: 'feishu-diag-head' },
      span('mute-lbl', L('飞书控制面状态', 'Feishu Control Plane')),
      btn(L('刷新', 'Refresh'), {
        cls: 'xs ghost feishu-diag-refresh',
        busyKey: 'feishu-diag',
        title: L('刷新飞书连接与投递诊断', 'Refresh Feishu health & delivery diagnostics'),
        onclick: refreshFeishuDiagnostics,
      })),
    h('div', { class: 'feishu-diag-summary-row' },
      h('span', { class: `feishu-diag-pill tabular ${pillTone}` },
        h('i', { class: `dot ${pillDot}` }),
        summaryText),
      diag.updated_ms ? span('feishu-diag-updated tabular', ago(diag.updated_ms)) : null),
    consumerRows,
    detailsEl);
}

export function buildMutePopover() {
  const now = Date.now();
  const isGlobal = globalMuted(now);
  const activeChIds = activeChannelMuteIds(now);
  const channels = S.notifiers || [];
  const hasChannels = channels.length > 0;
  const currentTarget = hasChannels && channels.some((c) => c.id === UI.muteTarget) ? UI.muteTarget : 'all';
  if (UI.muteTarget !== currentTarget) UI.muteTarget = currentTarget;
  const getTarget = () => (hasChannels ? (UI.muteTarget || 'all') : 'all');

  if (!UI.muteTimeVal) UI.muteTimeVal = defaultMuteTimeStr();

  const header = h('div', { class: 'mute-head' },
    h('div', { class: 'mute-title' },
      span(null, L('通知与静音设置', 'Notifications & Mute')),
      span('tag tabular', String(channels.length))),
    h('button', {
      type: 'button',
      class: 'mute-close',
      'aria-label': L('关闭通知设置', 'Close notification settings'),
      title: L('关闭', 'Close'),
      onclick: () => { UI.muteMenu = false; APP.rerender(); },
    }, '×'));

  let statusBanner = null;
  if (isGlobal || activeChIds.length > 0) {
    const globalIndef = isGlobal && isIndefiniteMute(S.muteUntil);
    const chIndefCount = activeChIds.filter((id) => isIndefiniteMute(channelMuteUntil(id, now))).length;
    const allChIndef = activeChIds.length > 0 && chIndefCount === activeChIds.length;
    const anyIndef = globalIndef || chIndefCount > 0;

    let bannerMain;
    if (globalIndef) {
      bannerMain = L('全部渠道已禁用（直到手动开启）', 'All channels disabled (until re-enabled)');
    } else if (isGlobal) {
      bannerMain = L(`全部渠道已静音至 ${muteUntilLabel(S.muteUntil)}`, `All channels muted until ${muteUntilLabel(S.muteUntil)}`);
    } else if (allChIndef) {
      bannerMain = L(`${activeChIds.length} 个渠道已禁用`, `${activeChIds.length} channel${activeChIds.length === 1 ? '' : 's'} disabled`);
    } else if (chIndefCount > 0) {
      bannerMain = L(`${activeChIds.length} 个渠道已静音/禁用`, `${activeChIds.length} channels muted/disabled`);
    } else {
      bannerMain = L(`${activeChIds.length} 个渠道已静音`, `${activeChIds.length} channel${activeChIds.length === 1 ? '' : 's'} muted`);
    }

    const bannerSub = globalIndef
      ? L('不会自动恢复 · Web 控制台不受影响', 'Stays off until re-enabled · Web console unaffected')
      : (isGlobal && activeChIds.length > 0
        ? L(`另含 ${activeChIds.length} 个单渠道静音设置`, `Plus ${activeChIds.length} per-channel mute${activeChIds.length === 1 ? '' : 's'}`)
        : (isGlobal
          ? L(`剩余 ${muteRemain(S.muteUntil)} · Web 控制台不受影响`, `${muteRemain(S.muteUntil)} left · Web console unaffected`)
          : L('点击下方渠道可单独开启/恢复，或一键恢复全部', 'Re-enable individually below or resume all channels')));
    const unmuteLabel = anyIndef
      ? ((!isGlobal || activeChIds.length > 0) ? L('恢复全部通知', 'Re-enable all') : L('立即恢复通知', 'Re-enable now'))
      : ((!isGlobal || activeChIds.length > 0) ? L('取消全部静音', 'Unmute all') : L('立即取消静音', 'Unmute now'));
    statusBanner = h('div', { class: 'mute-status' },
      h('div', { class: 'mute-status-text' },
        h('span', { class: 'tabular' }, bannerMain),
        h('span', { class: 'mute-status-sub tabular' }, bannerSub)),
      btn(unmuteLabel, {
        cls: 'xs',
        busyKey: 'mute',
        onclick: () => applyMuteRemote({ target: 'all', minutes: 0 }, 0),
      }));
  }

  const orderedChannels = [...channels].sort((a, b) => {
    const am = channelMuteUntil(a.id, now) > 0 ? 0 : 1;
    const bm = channelMuteUntil(b.id, now) > 0 ? 0 : 1;
    return am - bm || a.id.localeCompare(b.id);
  });

  const channelsSection = h('div', { class: 'mute-sec' },
    h('div', { class: 'mute-sec-head' },
      span('mute-lbl', L('已配置渠道', 'Configured channels')),
      hasChannels ? span('mute-hint', L('测试不受静音影响', 'Test bypasses mute')) : null),
    hasChannels
      ? h('div', { class: 'mute-ch-list' }, orderedChannels.map((ch) => buildChannelRow(ch, { isGlobal, now })))
      : h('div', { class: 'mute-empty' },
        L('暂未配置外部通知渠道。可在 ', 'No notification channels configured yet. Add '),
        h('code', null, 'config.toml'),
        L(' 的 ', ' entries under '),
        h('code', null, '[[notifiers]]'),
        L(' 中配置飞书、Telegram、Discord、Slack、企微、QQ、Webhook 或 macOS 通知。', ' to enable Feishu, Telegram, Discord, Slack, WeCom, QQ, Webhook, or macOS notifications.')));

  const targetSec = hasChannels
    ? h('div', { class: 'mute-sec' },
      span('mute-lbl', L('静音范围', 'Mute scope')),
      h('select', {
        class: 'inp sm mute-target',
        'aria-label': L('静音目标范围', 'Mute target scope'),
        value: currentTarget,
        onchange: (e) => { UI.muteTarget = e.target.value || 'all'; APP.schedule(); },
      },
      h('option', { value: 'all', selected: currentTarget === 'all' }, L('全部通知渠道', 'All channels')),
      ...channels.map((ch) => h(
        'option',
        { value: ch.id, selected: currentTarget === ch.id },
        `${ch.id} (${notifierKindLabel(ch.kind)})`,
      ))))
    : null;

  const numInp = h('input', {
    type: 'number',
    min: '1',
    max: '10080',
    class: 'inp sm tabular mute-num',
    value: UI.muteCustomVal,
    'aria-label': L('自定义静音时长', 'Custom mute duration'),
    oninput: (e) => { UI.muteCustomVal = e.target.value; },
  });
  const unitSel = h('select', {
    class: 'inp sm mute-unit',
    'aria-label': L('时长单位', 'Duration unit'),
    value: UI.muteCustomUnit,
    onchange: (e) => { UI.muteCustomUnit = e.target.value; },
  },
  h('option', { value: 'm', selected: UI.muteCustomUnit === 'm' }, L('分钟', 'min')),
  h('option', { value: 'h', selected: UI.muteCustomUnit === 'h' }, L('小时', 'hr')));

  const submitCustom = () => {
    const raw = Number(numInp.value);
    if (!Number.isFinite(raw) || raw <= 0) {
      toast(L('请输入大于 0 的时长', 'Enter a duration greater than 0'), 'warn');
      return;
    }
    const mins = unitSel.value === 'h' ? Math.round(raw * 60) : Math.round(raw);
    if (mins < 1 || mins > 10080) {
      toast(L('静音时长须在 1 分钟至 7 天之间', 'Mute duration must be between 1 minute and 7 days'), 'warn');
      return;
    }
    applyMuteRemote({ target: getTarget(), minutes: mins }, Date.now() + mins * 60000);
  };
  numInp.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') { e.preventDefault(); submitCustom(); }
  });

  const timeHint = span('dim tabular', '');
  const syncTimeHint = () => {
    const ts = timeStrToUntilMs(UI.muteTimeVal);
    timeHint.textContent = ts
      ? L(`将静音至 ${muteUntilLabel(ts)}`, `Will mute until ${muteUntilLabel(ts)}`)
      : L('请选择有效时间', 'Choose a valid time');
  };
  const timeInp = h('input', {
    type: 'time',
    class: 'inp sm tabular mute-time',
    value: UI.muteTimeVal,
    'aria-label': L('静音截止时刻', 'Mute until time'),
    oninput: (e) => { UI.muteTimeVal = e.target.value; syncTimeHint(); },
  });
  syncTimeHint();
  const submitTime = () => {
    const ts = timeStrToUntilMs(timeInp.value);
    if (!ts) {
      toast(L('请选择有效的截止时刻', 'Choose a valid cutoff time'), 'warn');
      return;
    }
    applyMuteRemote({ target: getTarget(), until_ms: ts }, ts);
  };

  const muteBusy = UI.busy.has('mute');
  const presets = [
    [L('15 分钟', '15 min'), () => applyMuteRemote({ target: getTarget(), minutes: 15 }, Date.now() + 900000), 'mute-preset'],
    [L('30 分钟', '30 min'), () => applyMuteRemote({ target: getTarget(), minutes: 30 }, Date.now() + 1800000), 'mute-preset'],
    [L('1 小时', '1 hour'), () => applyMuteRemote({ target: getTarget(), minutes: 60 }, Date.now() + 3600000), 'mute-preset'],
    [L('2 小时', '2 hours'), () => applyMuteRemote({ target: getTarget(), minutes: 120 }, Date.now() + 7200000), 'mute-preset'],
    [L('至明早 09:00', 'Until tomorrow 09:00'), () => {
      const ts = tomorrowAt9Ms();
      applyMuteRemote({ target: getTarget(), until_ms: ts }, ts);
    }, 'mute-preset'],
    [L('直到手动开启', 'Until re-enabled'), () => applyMuteRemote({ target: getTarget(), indefinite: true }, INDEFINITE_MUTE_MS), 'mute-preset mute-preset-indef'],
  ];

  return h('div', {
    class: 'mute-pop',
    role: 'dialog',
    'aria-label': L('通知静音与渠道设置', 'Notification mute & channel settings'),
  },
  h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
  header,
  statusBanner,
  channelsSection,
  buildFeishuDiagSection(S.feishuDiagnostics),
  h('div', { class: 'mute-sep' }),
  targetSec,
  h('div', { class: 'mute-sec' },
    span('mute-lbl', L('快捷静音 / 禁用', 'Quick mute / disable')),
    h('div', { class: 'mute-presets' }, presets.map(([l, fn, cls]) => h('button', {
      type: 'button',
      class: cls,
      disabled: muteBusy,
      onclick: fn,
    }, l)))),
  h('div', { class: 'mute-sec' },
    span('mute-lbl', L('自定义时长', 'Custom duration')),
    h('div', { class: 'mute-row' }, numInp, unitSel, btn(L('应用静音', 'Apply'), { cls: 'primary sm', busyKey: 'mute', onclick: submitCustom }))),
  h('div', { class: 'mute-sec' },
    h('div', { class: 'row', style: 'justify-content:space-between' }, span('mute-lbl', L('指定截止时刻', 'Until time')), timeHint),
    h('div', { class: 'mute-row' }, timeInp, btn(L('静音至此', 'Mute until'), { cls: 'sm', busyKey: 'mute', onclick: submitTime }))));
}

function buildTopbarPillState(now) {
  const channels = S.notifiers || [];
  const count = channels.length;
  const isGlobal = globalMuted(now);
  const partialIds = activeChannelMuteIds(now);
  const partialCount = mutedChannelCount(now);

  if (isGlobal) {
    if (isIndefiniteMute(S.muteUntil)) {
      return {
        cls: 'btn sm pill on mute-pill-muted',
        title: L('全部通知已禁用（直到手动开启）', 'All notifications disabled until manually re-enabled'),
        kids: [
          h('i', { class: 'dot dot-idle mute-dot-desk' }),
          span('mute-ico-mob', bellIcon(true)),
          span('mute-lbl-desk', L('通知已禁用 · 手动开启', 'Notify off')),
          span('mute-lbl-mob', L('禁用', 'Off')),
        ],
      };
    }
    const remain = muteRemain(S.muteUntil);
    return {
      cls: 'btn sm pill on mute-pill-muted',
      title: L(
        `全部通知已静音至 ${muteUntilLabel(S.muteUntil)}`,
        `All notifications muted until ${muteUntilLabel(S.muteUntil)}`,
      ),
      kids: [
        h('i', { class: 'dot dot-needs_permission mute-dot-desk' }),
        span('mute-ico-mob', bellIcon(true)),
        span('mute-lbl-desk', L(`通知已静音 · ${remain}`, `Muted · ${remain}`)),
        span('mute-lbl-mob', remain),
      ],
    };
  }
  if (partialCount > 0) {
    const indefCount = partialIds.filter((id) => isIndefiniteMute(channelMuteUntil(id, now))).length;
    const allIndef = indefCount === partialIds.length;
    const tipList = partialIds
      .map((id) => {
        const ts = channelMuteUntil(id, now);
        return isIndefiniteMute(ts)
          ? `${id} (${L('已禁用', 'Disabled')})`
          : `${id} (${muteUntilLabel(ts)})`;
      })
      .join(', ');
    const deskLabel = allIndef
      ? L(`通知 · ${partialCount} 渠道已禁用`, `Notify · ${partialCount} off`)
      : L(`通知 · ${partialCount} 渠道静音`, `Notify · ${partialCount} muted`);
    return {
      cls: 'btn sm pill on mute-pill-partial',
      title: allIndef
        ? L(`部分通知渠道已禁用：${tipList}`, `Channels disabled: ${tipList}`)
        : L(`部分通知渠道已静音：${tipList}`, `Channels muted: ${tipList}`),
      kids: [
        h('i', { class: `dot ${allIndef ? 'dot-idle' : 'dot-needs_permission'} mute-dot-desk` }),
        span('mute-ico-mob', bellIcon(true)),
        span('mute-lbl-desk', deskLabel),
        span('mute-lbl-mob', String(partialCount)),
      ],
    };
  }
  if (S.notifiersLoaded && count === 0) {
    return {
      cls: 'btn sm pill mute-pill-none mute-pill-icon-only',
      title: L('未配置外部通知渠道，点击查看配置说明', 'No external notification channels configured; click for setup info'),
      kids: [
        h('i', { class: 'dot dot-idle mute-dot-desk' }),
        span('mute-ico-mob', bellIcon(false)),
        span('mute-lbl-desk', L('通知：未配置', 'Notify: None')),
      ],
    };
  }
  const activeText = count > 1
    ? L(`通知：开启 (${count})`, `Notify: On (${count})`)
    : L('通知：开启', 'Notify: On');
  return {
    cls: 'btn sm pill mute-pill-icon-only',
    title: count > 0
      ? L(`已启用 ${count} 个通知渠道，点击设置静音或发送测试`, `${count} notification channel${count === 1 ? '' : 's'} active; click to mute or test`)
      : L('打开通知静音与渠道设置', 'Open notification mute & channel settings'),
    kids: [
      ...(count > 0 ? [h('i', { class: 'dot dot-live mute-dot-desk' })] : []),
      span(`mute-ico-mob${count > 0 ? ' is-active' : ''}`, bellIcon(false)),
      span('mute-lbl-desk', activeText),
    ],
  };
}

function buildThemePopover() {
  const pref = UI.themePref;
  const sysDark = systemTheme() === 'dark';
  const opts = [
    {
      mode: 'auto',
      label: L('跟随系统', 'System'),
      sub: L(sysDark ? '当前系统为夜间' : '当前系统为日间', sysDark ? 'Currently dark' : 'Currently light'),
      toastMsg: L('已设为跟随系统外观', 'Switched to system theme'),
    },
    {
      mode: 'light',
      label: L('日间模式', 'Light'),
      sub: L('始终使用浅色界面', 'Always use light appearance'),
      toastMsg: L('已切换为日间模式', 'Switched to light mode'),
    },
    {
      mode: 'dark',
      label: L('夜间模式', 'Dark'),
      sub: L('始终使用深色界面', 'Always use dark appearance'),
      toastMsg: L('已切换为夜间模式', 'Switched to dark mode'),
    },
  ];
  return h('div', {
    class: 'theme-pop',
    role: 'menu',
    'aria-label': L('主题外观设置', 'Theme appearance'),
  },
  h('div', { class: 'theme-pop-head' }, L('外观主题', 'Appearance')),
  ...opts.map((opt) => {
    const active = pref === opt.mode;
    return h('button', {
      type: 'button',
      role: 'menuitemradio',
      class: `theme-opt${active ? ' is-active' : ''}`,
      'aria-checked': active ? 'true' : 'false',
      'data-theme-opt': opt.mode,
      onclick: () => {
        applyTheme(opt.mode, { persist: true });
        UI.themeMenu = false;
        toast(opt.toastMsg, 'ok');
        APP.rerender();
      },
    },
    span('theme-opt-ico', themeModeIcon(opt.mode)),
    h('span', { class: 'theme-opt-txt' },
      span('theme-opt-lbl', opt.label),
      span('theme-opt-sub', opt.sub)),
    active ? span('theme-opt-check', '✓') : null);
  }),
  h('div', { class: 'theme-pop-sep' }),
  h('button', {
    type: 'button',
    role: 'menuitem',
    class: 'theme-opt',
    'data-action': 'open-window-zoom-settings',
    onclick: () => {
      UI.themeMenu = false;
      APP.openSettingsModal();
      APP.rerender();
    },
  },
  span('theme-opt-ico', zoomScaleIcon()),
  h('span', { class: 'theme-opt-txt' },
    span('theme-opt-lbl', L('窗口独立缩放设置', 'Window Zoom & Display')),
    span('theme-opt-sub', L('多屏多窗口独立缩放 · Ctrl/⌘ ± / 0', 'Per-window zoom · Ctrl/⌘ ± / 0'))),
  span('tag mono tabular theme-zoom-tag', `${S.windowZoom || WINDOW_ZOOM_DEFAULT}%`)),
  h('div', { class: 'theme-mob-extra' },
    h('button', {
      type: 'button',
      role: 'menuitem',
      class: 'theme-opt',
      onclick: () => { UI.themeMenu = false; openNetOverlayModal(); APP.rerender(); },
    },
    span('theme-opt-ico', netBridgeIcon()),
    h('span', { class: 'theme-opt-txt' },
      span('theme-opt-lbl', L('组网与远控接入', 'Network & Remote Bridge')),
      span('theme-opt-sub', L('Tailscale / EasyTier / 远控', 'Overlays & remote bridges')))),
    h('button', {
      type: 'button',
      role: 'menuitem',
      class: 'theme-opt',
      onclick: () => { UI.themeMenu = false; openMobilePairModal(); APP.rerender(); },
    },
    span('theme-opt-ico', qrMiniIcon(14)),
    h('span', { class: 'theme-opt-txt' },
      span('theme-opt-lbl', L('扫码配对其他设备', 'Pair Another Device')),
      span('theme-opt-sub', L('二维码与 6 位短码配对', 'QR & 6-digit pairing code'))))));
}

export function syncConnTitle() {
  const TOP = UI.topShell;
  if (!TOP?.connPill) return;
  const cs = connState();
  const connTip = `starfane ${S.version || '?'} · SSE ${S.conn} · seq ${S.lastSeq}${S.uptimeMs != null ? ` · ${L('运行', 'up')} ${dur(S.uptimeMs)}` : ''}`;
  TOP.connPill.title = cs !== 'live'
    ? `${connTip} · ${L('点击立即重连', 'Click to reconnect now')}`
    : connTip;
}

export function renderTop() {
  const cs = connState();
  const liveSessions = rootSessions().filter((s) => !s.is_subagent && s.state !== 'ended' && !!s.pane).length;
  const alerts = alertCount();
  const activePipes = allPipelines().filter((p) => !isFinished(p)).length;
  const pendingVerdicts = [...S.reviews.values()].reduce(
    (n, r) => n + (r.findings || []).filter((f) => f.falsifier?.verdict === 'needs_human' && !f.feedback).length,
    0,
  );
  const memCount = S.memoriesStats?.active || S.memoryActiveCount || 0;
  const counts = { workspace: liveSessions, inbox: alerts, pipelines: activePipes, reviews: pendingVerdicts, memory: memCount };
  const connTxt = {
    live: L('实时已连接', 'Live'),
    connecting: L('重连中…', 'Reconnecting…'),
    restarting: L('升级重启中…', 'Restarting…'),
    down: L('连接已断开', 'Disconnected'),
  }[cs] || L('重连中…', 'Reconnecting…');
  const connTip = `starfane ${S.version || '?'} · SSE ${S.conn} · seq ${S.lastSeq}${S.uptimeMs != null ? ` · ${L('运行', 'up')} ${dur(S.uptimeMs)}` : ''}`;
  const bar = $('#topbar');
  let TOP = UI.topShell;
  if (!TOP || TOP.bar !== bar) {
    const nav = h('nav', { class: 'nav-seg', role: 'tablist', 'aria-label': L('主导航', 'Primary navigation') });
    const connPill = h('button', {
      type: 'button',
      class: 'status-ind pill-soft conn-pill',
      onclick: () => {
        if (connState() !== 'live') {
          pollHealth();
          connectSSE();
        }
      },
    });
    const updateBtn = h('button', {
      type: 'button',
      class: 'btn sm pill top-update-btn',
      hidden: true,
      onclick: () => reloadForUpdate(),
    }, span('top-upd-desk', L('新版 · 刷新', 'Update · Reload')), span('top-upd-mob', L('刷新', 'Reload')));
    const usageBtn = h('button', {
      type: 'button',
      class: 'btn sm pill top-usage-btn',
      onclick: () => {
        UI.usageTab = 'tokens';
        UI.modal = 'usage';
        if (S.usageState === 'idle') loadUsage(S.usageDays);
        APP.rerender();
      },
    });
    const quotaBtn = h('button', {
      type: 'button',
      class: 'btn sm pill top-quota-btn',
      onclick: () => {
        UI.usageTab = 'quota';
        UI.modal = 'usage';
        const hid = S.quotaHost || 'local';
        if (!S.quotaByHost.has(hid)) loadQuotaCache(hid);
        APP.rerender();
      },
    });
    const netBtn = h('button', {
      type: 'button',
      class: 'btn sm pill top-net-btn',
      onclick: () => openNetOverlayModal(),
    });
    const pairBtn = h('button', {
      type: 'button',
      class: 'btn sm pill top-pair-btn',
      'aria-label': L('扫码配对', 'Mobile Pair'),
      title: L('移动端扫码或 6 位短码快速配对登录', 'Pair mobile device via QR code or 6-digit short code'),
      onclick: () => openMobilePairModal(),
    }, qrMiniIcon(14), span('top-pair-lbl', L('扫码配对', 'Pair')));
    const zoomBtn = h('button', {
      type: 'button',
      class: 'btn sm pill top-zoom-btn',
      'data-action': 'window-zoom',
      hidden: true,
      onclick: (e) => {
        if (e?.shiftKey) {
          const z = resetWindowZoom();
          showWindowZoomToast(z);
          APP.rerender();
        } else {
          APP.openSettingsModal();
        }
      },
    });
    const themeBtn = h('button', {
      type: 'button',
      class: 'btn sm pill top-theme-btn',
      'aria-haspopup': 'menu',
      'aria-expanded': 'false',
      onclick: (e) => {
        e?.stopPropagation?.();
        if (UI.slash?.open) APP.closeSlashMenu();
        if (UI.mobileComposerToolsOpen) UI.mobileComposerToolsOpen = false;
        if (e?.shiftKey) {
          UI.themeMenu = false;
          const next = toggleTheme();
          toast(
            next === 'dark'
              ? L('已切换为夜间模式', 'Switched to dark mode')
              : L('已切换为日间模式', 'Switched to light mode'),
            'ok',
          );
        } else {
          UI.themeMenu = !UI.themeMenu;
          if (UI.themeMenu) UI.muteMenu = false;
        }
        APP.rerender();
      },
    });
    const themePopSlot = h('div');
    const themeWrap = h('div', { class: 'theme-wrap' }, themeBtn, themePopSlot);
    const muteBtn = h('button', {
      type: 'button',
      class: 'btn sm pill',
      'aria-haspopup': 'dialog',
      'aria-expanded': 'false',
      onclick: (e) => {
        e?.stopPropagation?.();
        if (UI.slash?.open) APP.closeSlashMenu();
        if (UI.mobileComposerToolsOpen) UI.mobileComposerToolsOpen = false;
        UI.muteMenu = !UI.muteMenu;
        if (UI.muteMenu) {
          UI.themeMenu = false;
          loadNotifiers({ silent: true });
        }
        APP.rerender();
      },
    });
    const mutePopSlot = h('div');
    const muteWrap = h('div', { class: 'mute-wrap' }, muteBtn, mutePopSlot);
    bar.replaceChildren(
      h('a', { class: 'brand', href: '#/workspace' },
        h('img', { class: 'logo', src: '/assets/logo.svg', alt: '', width: 26, height: 26 }),
        h('span', null, 'starfane')),
      nav,
      h('div', { class: 'top-tools' }, connPill, updateBtn, usageBtn, quotaBtn, netBtn, pairBtn, zoomBtn, themeWrap, muteWrap),
    );
    const mobileNav = $('#mobile-nav');
    TOP = { bar, nav, mobileNav, connPill, updateBtn, usageBtn, quotaBtn, netBtn, netBtnKey: '', pairBtn, zoomBtn, themeBtn, themeBtnKey: '', themePopSlot, themePopKey: '', muteBtn, muteBtnKey: '', mutePopSlot, popKey: '' };
    UI.topShell = TOP;
  }
  TOP.nav.replaceChildren(...VIEWS.map((v, i) => h('a', {
    class: `nav-tab${UI.view === v ? ' on' : ''}`,
    href: `#/${v}`,
    role: 'tab',
    title: L(`${viewLabel(v)}（快捷键 ${i + 1}）`, `${viewLabel(v)} (Shortcut ${i + 1})`),
  }, viewLabel(v), counts[v] ? span(`nav-count${v === 'inbox' ? ' attn' : ''}`, counts[v]) : null)));
  if (TOP.mobileNav) {
    TOP.mobileNav.setAttribute('role', 'tablist');
    TOP.mobileNav.setAttribute('aria-label', L('主导航', 'Primary navigation'));
    TOP.mobileNav.replaceChildren(...VIEWS.map((v) => h('a', {
      class: `mnav-tab${UI.view === v ? ' on' : ''}`,
      href: `#/${v}`,
      role: 'tab',
      'aria-selected': UI.view === v ? 'true' : 'false',
      'aria-label': viewLabel(v),
    },
    h('span', { class: 'mnav-ico-wrap' },
      mobileTabIcon(v),
      counts[v] && v !== 'memory' ? span(`mnav-badge${v === 'inbox' ? ' attn' : ''}`, counts[v] > 99 ? '99+' : String(counts[v])) : null),
    span('mnav-lbl', mobileViewLabel(v)))));
  }
  TOP.connPill.className = `status-ind pill-soft conn-pill is-${cs}`;
  TOP.connPill.title = cs !== 'live'
    ? `${connTip} · ${L('点击立即重连', 'Click to reconnect now')}`
    : connTip;
  TOP.connPill.setAttribute('aria-label', connTxt);
  TOP.connPill.replaceChildren(h('i', { class: `dot dot-${cs}` }), span('conn-label', connTxt));
  if (TOP.updateBtn) {
    TOP.updateBtn.hidden = !S.uiUpdateAvailable;
    TOP.updateBtn.title = L(
      '控制台已升级到新版本，点击立即刷新以加载新版资源（当前草稿/弹窗会随页面刷新重置）',
      'A newer console build is ready — click to reload and load the new assets',
    );
  }
  TOP.bar.classList.toggle('has-update', Boolean(S.uiUpdateAvailable));

  const todayTok = isFin(S.todayUsage?.total_tokens) ? S.todayUsage.total_tokens : null;
  const todayLabel = todayTok != null
    ? L(`今日 ${fmtTokens(todayTok)} tok`, `Today ${fmtTokens(todayTok)} tok`)
    : L('Token 统计', 'Tokens');
  TOP.usageBtn.replaceChildren(
    span('top-usage-desk', todayLabel),
    span('top-usage-mob', todayTok != null ? fmtTokens(todayTok) : L('用量', 'Usage')),
  );
  TOP.usageBtn.title = todayTok != null
    ? L(`今日总消耗 ${fmtTokens(todayTok)} tokens（输入 ${fmtTokens(S.todayUsage?.input_tokens || 0)} · 输出 ${fmtTokens(S.todayUsage?.output_tokens || 0)}），点击查看每日与会话用量`, `Today ${fmtTokens(todayTok)} tokens (in ${fmtTokens(S.todayUsage?.input_tokens || 0)} · out ${fmtTokens(S.todayUsage?.output_tokens || 0)}) — click for usage stats`)
    : L('查看每日与会话 Token 消耗统计', 'View daily & per-session token usage');

  if (TOP.quotaBtn) {
    const qMode = UI.quotaDisplayMode || 'auto';
    const findMinBucket = (rep) => {
      if (rep?.status !== 'ok') return null;
      let best = null;
      for (const g of (rep.groups || [])) {
        for (const b of (g?.buckets || [])) {
          if (!b?.disabled && isFin(b?.remaining_pct)) {
            if (!best || b.remaining_pct < best.pct) {
              best = {
                pct: b.remaining_pct,
                group: g?.name || '',
                win: b?.window === '5h' ? '5h' : b?.window === 'weekly' ? L('周限额', 'Weekly') : (b?.name || b?.window || ''),
              };
            }
          }
        }
      }
      return best;
    };
    const fmtDshBalance = (rep) => {
      if (rep?.status !== 'ok') return null;
      const bal = isFin(rep?.wallet?.total_balance)
        ? rep.wallet.total_balance
        : (isFin(rep?.credits?.remaining) ? rep.credits.remaining : null);
      if (bal == null) return null;
      const unit = String(rep?.wallet?.currency || rep?.credits?.unit || 'CNY').trim().toUpperCase();
      if (unit === 'CNY' || unit === 'RMB') return `DSH ¥${bal.toFixed(2)}`;
      if (unit === 'USD') return `DSH $${bal.toFixed(2)}`;
      return `DSH ${bal.toFixed(2)}${unit ? ` ${unit}` : ''}`;
    };
    const summarizeQuotaSnap = (snap) => {
      const agents = Array.isArray(snap?.agents) ? snap.agents : [];
      const agyRep = agents.find((a) => a?.agent === 'agy');
      const codexRep = agents.find((a) => a?.agent === 'codex');
      const dshRep = agents.find((a) => a?.agent === 'dsh');
      const agyBest = findMinBucket(agyRep);
      const codexBest = findMinBucket(codexRep);
      const dshText = fmtDshBalance(dshRep);
      const hasAny = Boolean(agyBest || codexBest || dshText);
      const matchesMode = qMode === 'agy'
        ? Boolean(agyBest)
        : qMode === 'codex'
          ? Boolean(codexBest)
          : qMode === 'dsh'
            ? Boolean(dshText)
            : qMode === 'both'
              ? Boolean(agyBest || codexBest)
              : hasAny;
      return { agyBest, codexBest, dshRep, dshText, hasAny, matchesMode };
    };
    const candidateHids = ['local'];
    if (S.quotaHost && S.quotaHost !== 'local') candidateHids.push(S.quotaHost);
    const otherHids = [...S.quotaByHost.entries()]
      .filter(([hid]) => !candidateHids.includes(hid))
      .sort((a, b) => (b[1]?.updated_ms || 0) - (a[1]?.updated_ms || 0))
      .map(([hid]) => hid);
    candidateHids.push(...otherHids);

    let pickedHid = 'local';
    let picked = summarizeQuotaSnap(S.quotaByHost.get('local'));
    if (!picked.matchesMode) {
      let firstAny = picked.hasAny ? { hid: 'local', sum: picked } : null;
      for (let i = 1; i < candidateHids.length; i++) {
        const hid = candidateHids[i];
        const sum = summarizeQuotaSnap(S.quotaByHost.get(hid));
        if (sum.matchesMode) {
          pickedHid = hid;
          picked = sum;
          firstAny = null;
          break;
        }
        if (!firstAny && sum.hasAny) {
          firstAny = { hid, sum };
        }
      }
      if (firstAny) {
        pickedHid = firstAny.hid;
        picked = firstAny.sum;
      }
    }

    const { agyBest, codexBest, dshText } = picked;
    const anyLoading = [...S.quotaLoading].some((k) => k.startsWith(`${pickedHid}:`) || k.startsWith('local:') || (S.quotaHost && k.startsWith(`${S.quotaHost}:`)));
    let pillText = L('额度', 'Quota');
    if (anyLoading) {
      pillText = L('查额中…', 'Quota…');
    } else if (qMode === 'codex') {
      pillText = codexBest ? `CX ${Math.round(codexBest.pct)}%` : 'CX —';
    } else if (qMode === 'agy') {
      pillText = agyBest ? `AGY ${Math.round(agyBest.pct)}%` : 'AGY —';
    } else if (qMode === 'dsh') {
      pillText = dshText || 'DSH —';
    } else if (qMode === 'both') {
      const segs = [];
      if (agyBest) segs.push(`AGY ${Math.round(agyBest.pct)}%`);
      if (codexBest) segs.push(`CX ${Math.round(codexBest.pct)}%`);
      pillText = segs.length ? segs.join(' · ') : L('额度', 'Quota');
    } else if (qMode === 'all') {
      const segs = [];
      if (agyBest) segs.push(`AGY ${Math.round(agyBest.pct)}%`);
      if (codexBest) segs.push(`CX ${Math.round(codexBest.pct)}%`);
      if (dshText) segs.push(dshText);
      pillText = segs.length ? segs.join(' · ') : L('额度', 'Quota');
    } else {
      const primary = agyBest
        ? { agentLabel: 'AGY', ...agyBest }
        : (codexBest ? { agentLabel: 'Codex', ...codexBest } : null);
      pillText = primary != null
        ? L(`额度 ${Math.round(primary.pct)}%`, `Quota ${Math.round(primary.pct)}%`)
        : (dshText || L('额度', 'Quota'));
    }
    TOP.quotaBtn.textContent = pillText;
    const parts = [];
    if (pickedHid !== 'local' && picked.hasAny) {
      parts.push(`[${hostDisplayName(pickedHid)}]`);
    }
    if (agyBest) {
      const agyRound = Math.round(agyBest.pct);
      const srcDesc = [agyBest.group, agyBest.win].filter(Boolean).join(' · ');
      parts.push(L(
        `AGY 最低剩余 ${agyRound}%${srcDesc ? `（${srcDesc}）` : ''} [按 AGY 全部启用配额窗口最小值]`,
        `AGY min remaining ${agyRound}%${srcDesc ? ` (${srcDesc})` : ''} [min across active AGY windows]`,
      ));
    }
    if (codexBest) {
      const codexDesc = [codexBest.group, codexBest.win].filter(Boolean).join(' · ');
      parts.push(`Codex ${Math.round(codexBest.pct)}%${codexDesc ? ` (${codexDesc})` : ''}`);
    }
    if (dshText) {
      parts.push(dshText);
    }
    TOP.quotaBtn.title = parts.length
      ? `${parts.join(' · ')} · ${L('点击查看或一键查询全部 Agent 额度', 'Click to view or query all 4 agents')}`
      : L('按需查询各主机 4 个 Agent 账号额度（不后台轮询）', 'On-demand 4-agent quota inspector (no background polling)');
  }

  if (TOP.netBtn) {
    const netLangKey = getLang();
    if (TOP.netBtnKey !== netLangKey) {
      TOP.netBtnKey = netLangKey;
      const netTip = L(
        '组网与远控接入：探测 EasyTier / Tailscale / ZeroTier / WireGuard 与 ToDesk / 向日葵 / UU 桥接配置',
        'Network & Remote Bridge: inspect overlay presets and remote-desktop bridge templates',
      );
      TOP.netBtn.title = netTip;
      TOP.netBtn.setAttribute('aria-label', L('组网与远控接入', 'Network & Remote Bridge'));
      TOP.netBtn.replaceChildren(
        netBridgeIcon(),
        span('top-net-desk', L('组网与远控接入', 'Network')),
        span('top-net-mob', L('组网', 'Net')),
      );
    }
  }

  if (TOP.pairBtn) {
    const pairLbl = TOP.pairBtn.querySelector('.top-pair-lbl');
    const wantLbl = L('扫码配对', 'Pair');
    if (pairLbl && pairLbl.textContent !== wantLbl) pairLbl.textContent = wantLbl;
    TOP.pairBtn.title = L('移动端扫码或 6 位短码快速配对登录', 'Pair mobile device via QR code or 6-digit short code');
    TOP.pairBtn.setAttribute('aria-label', L('扫码配对', 'Mobile Pair'));
  }

  if (TOP.zoomBtn) {
    const z = Number(S.windowZoom) || WINDOW_ZOOM_DEFAULT;
    const showZoom = z !== WINDOW_ZOOM_DEFAULT;
    TOP.zoomBtn.hidden = !showZoom;
    if (showZoom) {
      const zTxt = `${z}%`;
      if (TOP.zoomBtn.textContent !== zTxt) TOP.zoomBtn.textContent = zTxt;
      const zTip = L(
        `当前窗口独立缩放 ${z}%（点击打开缩放控制，Ctrl/⌘+0 重置 100%）`,
        `Window zoom ${z}% (Click to open zoom controls, Ctrl/⌘+0 to reset 100%)`,
      );
      if (TOP.zoomBtn.title !== zTip) TOP.zoomBtn.title = zTip;
      TOP.zoomBtn.setAttribute('aria-label', zTip);
    }
  }

  const isDark = resolvedTheme() === 'dark';
  const pref = UI.themePref;
  const modeLabel = pref === 'auto'
    ? L(`跟随系统（当前${isDark ? '夜间' : '日间'}）`, `System (${isDark ? 'Dark' : 'Light'})`)
    : isDark
      ? L('夜间模式', 'Dark mode')
      : L('日间模式', 'Light mode');
  const nextThemeBtnCls = `btn sm pill top-theme-btn${pref === 'auto' ? ' is-auto' : ''}${isDark ? ' is-dark' : ''}`;
  const nextThemeExpanded = UI.themeMenu ? 'true' : 'false';
  const nextThemeAria = L(`外观主题：${modeLabel}`, `Theme: ${modeLabel}`);
  const nextThemeTitle = L(
    `当前主题：${modeLabel} · 点击选择「跟随系统 / 日间 / 夜间」（Shift+点击直接切换）`,
    `Theme: ${modeLabel} · Click to choose System / Light / Dark (Shift+click to toggle)`,
  );
  if (TOP.themeBtn.className !== nextThemeBtnCls) TOP.themeBtn.className = nextThemeBtnCls;
  if (TOP.themeBtn.getAttribute('aria-expanded') !== nextThemeExpanded) {
    TOP.themeBtn.setAttribute('aria-expanded', nextThemeExpanded);
  }
  if (TOP.themeBtn.getAttribute('aria-label') !== nextThemeAria) {
    TOP.themeBtn.setAttribute('aria-label', nextThemeAria);
  }
  if (TOP.themeBtn.title !== nextThemeTitle) TOP.themeBtn.title = nextThemeTitle;
  const nextThemeBtnKey = `${getLang()}|${pref}|${isDark ? 1 : 0}`;
  if (TOP.themeBtnKey !== nextThemeBtnKey) {
    TOP.themeBtnKey = nextThemeBtnKey;
    TOP.themeBtn.replaceChildren(themeModeIcon(pref));
  }

  const themePopKey = UI.themeMenu
    ? `open:${getLang()}:${pref}:${systemTheme()}:${S.windowZoom || WINDOW_ZOOM_DEFAULT}`
    : 'closed';
  if (TOP.themePopKey !== themePopKey) {
    TOP.themePopKey = themePopKey;
    if (UI.themeMenu) {
      TOP.themePopSlot.replaceChildren(
        h('div', {
          class: 'theme-backdrop',
          'aria-hidden': 'true',
          onclick: () => { UI.themeMenu = false; APP.rerender(); },
        }),
        buildThemePopover(),
      );
    } else {
      TOP.themePopSlot.replaceChildren();
    }
  }

  const now = Date.now();
  const pill = buildTopbarPillState(now);
  if (TOP.muteBtn.title !== pill.title) TOP.muteBtn.title = pill.title;
  if (TOP.muteBtn.className !== pill.cls) TOP.muteBtn.className = pill.cls;
  const nextMuteExpanded = UI.muteMenu ? 'true' : 'false';
  if (TOP.muteBtn.getAttribute('aria-expanded') !== nextMuteExpanded) {
    TOP.muteBtn.setAttribute('aria-expanded', nextMuteExpanded);
  }
  const kidsSig = pill.kids.map((k) => k?.textContent || '').join('|');
  const nextMuteBtnKey = `${getLang()}|${pill.cls}|${pill.title}|${pill.kids.length}|${kidsSig}`;
  if (TOP.muteBtnKey !== nextMuteBtnKey) {
    TOP.muteBtnKey = nextMuteBtnKey;
    TOP.muteBtn.replaceChildren(...pill.kids);
  }
  TOP.bar.classList.toggle('has-mute-open', Boolean(UI.muteMenu || UI.themeMenu));

  const busySig = [...UI.busy]
    .filter((k) => k === 'mute' || k === 'feishu-diag' || k.startsWith('mute:') || k.startsWith('notify-test:'))
    .sort()
    .join(',');
  const activeMask = `${globalMuted(now) ? 1 : 0}:${activeChannelMuteIds(now).join(',')}`;
  const popKey = UI.muteMenu
    ? `open:${getLang()}:${notifiersDiffSig()}:${activeMask}:${UI.muteTarget}:${busySig}`
    : 'closed';
  if (TOP.popKey !== popKey) {
    TOP.popKey = popKey;
    if (UI.muteMenu) {
      TOP.mutePopSlot.replaceChildren(
        h('div', {
          class: 'mute-backdrop',
          'aria-hidden': 'true',
          onclick: () => { UI.muteMenu = false; APP.rerender(); },
        }),
        buildMutePopover(),
      );
    } else {
      TOP.mutePopSlot.replaceChildren();
    }
  }
}

let lastDiskAlertSig = '';

function fmtMiB(bytes) {
  return `${((Number(bytes) || 0) / (1024 * 1024)).toFixed(1)} MB`;
}

export function renderDiskAlertBar() {
  const el = $('#disk-alert-bar');
  if (!el) return;
  const alerts = Array.isArray(S.diskAlerts) ? S.diskAlerts : [];
  const busySig = [...UI.busy]
    .filter((k) => k.startsWith('disk-dismiss:') || k.startsWith('suspend:'))
    .sort()
    .join(',');
  const sig = `${getLang()}|${busySig}|${alerts.map((a) => `${a.id}:${a.file_size_bytes}:${a.estimated_write_bps}:${a.consecutive_rewrites}`).join('|')}`;
  if (sig === lastDiskAlertSig) return;
  lastDiskAlertSig = sig;
  if (!alerts.length) {
    el.classList.add('ws-hidden');
    el.replaceChildren();
    return;
  }
  el.classList.remove('ws-hidden');
  el.replaceChildren(...alerts.map((a) => {
    const sid = a.session_id || '';
    const canSuspend = Boolean(sid && S.sessions.get(sid) && S.sessions.get(sid).state !== 'suspended' && S.sessions.get(sid).state !== 'ended');
    const suspending = Boolean(sid && UI.busy.has(`suspend:${sid}`));
    const dismissing = UI.busy.has(`disk-dismiss:${a.id}`);
    return h('div', { class: 'disk-alert-row' },
      h('div', { class: 'disk-alert-main' },
        span('disk-alert-badge', L('AGY 磁盘写放大告警', 'AGY Disk-Burn Alert')),
        span('disk-alert-host', a.host_display_name || a.host_id || 'local'),
        h('span', { class: 'disk-alert-text' },
          L('会话 ', 'Session '),
          h('strong', {}, a.session_label || sid || 'AGY'),
          L(' 的 ', ' '),
          h('code', {}, a.file_name || 'task.log'),
          L(
            `（${fmtMiB(a.file_size_bytes)}，估算写速 ~${fmtMiB(a.estimated_write_bps)}/s）正在持续整文件覆写。`,
            ` (${fmtMiB(a.file_size_bytes)}, ~${fmtMiB(a.estimated_write_bps)}/s) is rewriting in full repeatedly.`,
          ),
        ),
      ),
      h('div', { class: 'disk-alert-acts' },
        sid && S.sessions.has(sid)
          ? btn(L('定位会话', 'Open'), {
            cls: 'sm',
            onclick: () => APP.openSession(sid),
          })
          : null,
        canSuspend
          ? btn(suspending ? L('休眠中…', 'Suspending…') : L('休眠止损', 'Suspend'), {
            cls: 'sm danger',
            disabled: suspending,
            onclick: () => suspendSessionApi(sid),
          })
          : null,
        btn(dismissing ? L('处理中…', '…') : L('暂忽略 15m', 'Snooze 15m'), {
          cls: 'sm ghost',
          disabled: dismissing,
          onclick: () => dismissDiskAlertApi(a.id),
        }),
      ),
    );
  }));
}
