// starfane web console — local & SSH remote dev port auto-discovery & 1-click preview popover
import { btn, copyText, errText, errorBanner, h, skeleton, span } from './dom.js';
import { loadSessionPortsApi } from './api.js';
import { externalArrowSvg } from './linked_docs.js';
import { L } from './i18n.js';
import { S, UI, hostDisplayName, hostOf, isRemoteHost } from './store.js';

const SVG_NS = 'http://www.w3.org/2000/svg';
const AUTO_PROBE_INTERVAL_MS = 30_000;
const MAX_CLIENT_PORT_CACHE = 128;

// Map<sessionId, { data, ts, loading, err }>
const portsStateMap = new Map();
let openPortsSid = null;
let listenersBound = false;

export function portsPlugIconSvg(size = 14) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('width', String(size));
  svg.setAttribute('height', String(size));
  svg.setAttribute('fill', 'none');
  svg.setAttribute('stroke', 'currentColor');
  svg.setAttribute('stroke-width', '1.5');
  svg.setAttribute('stroke-linecap', 'round');
  svg.setAttribute('stroke-linejoin', 'round');
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('class', 'ws-head-ico');
  const circle = document.createElementNS(SVG_NS, 'circle');
  circle.setAttribute('cx', '8');
  circle.setAttribute('cy', '8');
  circle.setAttribute('r', '6');
  const p1 = document.createElementNS(SVG_NS, 'path');
  p1.setAttribute('d', 'M2.3 8h11.4M8 2.1c1.7 1.7 2.6 3.7 2.6 5.9S9.7 12.2 8 13.9M8 2.1C6.3 3.8 5.4 5.8 5.4 8s.9 4.2 2.6 5.9');
  svg.append(circle, p1);
  return svg;
}

function isBrowserLoopbackHost(hostname) {
  const hName = String(hostname || '').trim().toLowerCase();
  return !hName
    || hName === 'localhost'
    || hName === '127.0.0.1'
    || hName === '::1'
    || hName === '[::1]'
    || hName.startsWith('127.');
}

function formatHostForUrl(hostname) {
  const clean = String(hostname || '').trim();
  if (clean.includes(':') && !clean.startsWith('[')) return `[${clean}]`;
  return clean;
}

/**
 * Compute the optimal browser preview URL for `portItem`:
 * - When accessing the local hub from LAN/EasyTier/Tailscale (`window.location.hostname` is non-loopback)
 *   and the local service is bound to `0.0.0.0`/`*`/`::`, automatically substitute `window.location.hostname`.
 * - For remote SSH sessions bound to non-loopback interfaces, use the backend-resolved remote host URL.
 * - For remote SSH sessions bound to `127.0.0.1`, point to `http(s)://127.0.0.1:<port>` (paired with `ssh -NL`).
 */
export function resolveClientPreviewUrl(portItem, portsResp) {
  const portNum = Number(portItem?.port);
  if (!Number.isInteger(portNum) || portNum <= 0 || portNum > 65535) return '';
  const proto = portItem.protocol === 'https' ? 'https' : 'http';
  let pathPart = '/';
  if (portItem.preview_url) {
    try {
      const parsed = new URL(portItem.preview_url);
      if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
        pathPart = `${parsed.pathname || '/'}${parsed.search || ''}${parsed.hash || ''}`;
      }
    } catch (err) {
      console.debug('invalid port preview_url fallback:', err);
      pathPart = '/';
    }
  }

  const winHost = typeof window !== 'undefined' ? window.location.hostname : '127.0.0.1';
  const browserIsRemoteToHub = !isBrowserLoopbackHost(winHost);
  const isWildcardBind = ['*', '0.0.0.0', '::'].includes(String(portItem?.bind_addr || '').trim());

  let candidate;
  if (!portsResp?.is_remote) {
    if (browserIsRemoteToHub && !portItem.local_only && isWildcardBind) {
      candidate = `${proto}://${formatHostForUrl(winHost)}:${portNum}${pathPart}`;
    } else {
      candidate = portItem.preview_url || `${proto}://localhost:${portNum}${pathPart}`;
    }
  } else {
    candidate = portItem.preview_url || `${proto}://127.0.0.1:${portNum}${pathPart}`;
  }
  return /^https?:\/\//i.test(String(candidate || ''))
    ? candidate
    : `${proto}://127.0.0.1:${portNum}/`;
}

function getOrCreatePortEntry(sid) {
  let entry = portsStateMap.get(sid);
  if (!entry) {
    if (portsStateMap.size >= MAX_CLIENT_PORT_CACHE) {
      const oldestKey = portsStateMap.keys().next().value;
      if (oldestKey !== undefined) portsStateMap.delete(oldestKey);
    }
    entry = { data: null, ts: 0, loading: false, err: null };
    portsStateMap.set(sid, entry);
  }
  return entry;
}

function ensureDismissListeners() {
  if (listenersBound || typeof document === 'undefined') return;
  listenersBound = true;
  document.addEventListener('pointerdown', (e) => {
    if (!openPortsSid) return;
    if (e.target instanceof Element && e.target.closest('.ws-ports-wrap')) return;
    closePortsPopover();
  });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && openPortsSid) {
      e.stopPropagation();
      closePortsPopover();
    }
  });
}

export function closePortsPopover() {
  if (!openPortsSid) return;
  const prevSid = openPortsSid;
  openPortsSid = null;
  patchPortsDom(prevSid);
}

async function fetchSessionPorts(sid, { refresh = false } = {}) {
  const entry = getOrCreatePortEntry(sid);
  if (entry.loading) return;
  entry.loading = true;
  if (refresh) entry.err = null;
  patchPortsDom(sid);
  try {
    const res = await loadSessionPortsApi(sid, { refresh });
    entry.data = res;
    entry.ts = Date.now();
    entry.err = null;
  } catch (e) {
    entry.err = errText(e);
    entry.ts = Date.now();
  } finally {
    entry.loading = false;
    patchPortsDom(sid);
  }
}

export function maybeAutoProbeSessionPorts(s) {
  if (openPortsSid && UI.selSession && openPortsSid !== UI.selSession) {
    closePortsPopover();
  }
  if (!s || !s.session_id || s.state === 'ended' || s.state === 'suspended') return;
  if (typeof document !== 'undefined' && document.visibilityState !== 'visible') return;
  const sid = s.session_id;
  if (!openPortsSid) {
    if (UI.focusMode) return;
    if (typeof document !== 'undefined') {
      const escapedSid = typeof CSS !== 'undefined' && typeof CSS.escape === 'function' ? CSS.escape(sid) : sid;
      const btn = document.querySelector(`.ws-ports-btn[data-sid="${escapedSid}"]`);
      if (btn && btn.offsetParent === null) return;
    }
  }
  const entry = portsStateMap.get(sid);
  const now = Date.now();
  if (entry && (entry.loading || (now - entry.ts) < AUTO_PROBE_INTERVAL_MS)) return;
  fetchSessionPorts(sid, { refresh: false });
}

function sourceLabel(src) {
  switch (src) {
    case 'process_tree+url':
      return L('进程树 + 终端链接', 'Process + URL');
    case 'terminal_url':
      return L('终端 / 对话 URL', 'Terminal / Chat URL');
    case 'remote_url':
      return L('云端 / 远端可达服务', 'Cloud / Remote URL');
    default:
      return L('子进程监听', 'Process tree');
  }
}

function renderPortRow(portItem, data) {
  const isRemote = Boolean(data?.is_remote);
  const previewUrl = resolveClientPreviewUrl(portItem, data);
  const winHost = typeof window !== 'undefined' ? window.location.hostname : '127.0.0.1';
  const hubLoopbackBlocked = !isRemote && portItem.local_only && !isBrowserLoopbackHost(winHost);
  const needsSshTunnel = isRemote && portItem.local_only;

  const bindPill = needsSshTunnel
    ? span('tag warn mono', L(`远端回环 ${portItem.bind_addr}`, `Remote loopback ${portItem.bind_addr}`))
    : span(
      `tag mono ${portItem.local_only ? '' : 'ok'}`,
      portItem.local_only ? portItem.bind_addr : L(`可直连 ${portItem.bind_addr}`, `Open ${portItem.bind_addr}`),
    );

  const openLink = previewUrl ? h('a', {
    class: `btn xs ${needsSshTunnel || hubLoopbackBlocked ? 'ghost' : 'primary'} ports-open-btn`,
    href: previewUrl,
    target: '_blank',
    rel: 'noopener noreferrer',
    title: previewUrl,
  },
  span(null, needsSshTunnel ? L('隧道后打开', 'Open local') : L('新标签页打开预览', 'Open Preview')),
  externalArrowSvg(11)) : null;

  const tunnelCmd = portItem.ssh_tunnel_cmd || '';
  const copyTunnelBtn = tunnelCmd ? h('button', {
    type: 'button',
    class: `btn xs ${needsSshTunnel ? 'primary' : 'ghost'} ports-tunnel-btn`,
    title: tunnelCmd,
    onclick: (e) => copyText(tunnelCmd, e.currentTarget),
  }, needsSshTunnel ? L('复制 SSH 隧道命令', 'Copy SSH Tunnel') : L('复制隧道', 'Tunnel')) : null;

  return h('div', { class: `ports-item${needsSshTunnel ? ' is-tunnel' : ''}` },
    h('div', { class: 'ports-item-top' },
      h('div', { class: 'ports-item-left' },
        span('ports-num mono tabular', `:${portItem.port}`),
        portItem.process
          ? span('ports-proc mono', portItem.process)
          : (portItem.source === 'remote_url' ? span('ports-proc mono', L('云端', 'Cloud')) : null),
        portItem.pid ? span('muted mono ports-pid tabular', `PID ${portItem.pid}`) : null),
      bindPill),
    h('div', { class: 'ports-item-meta' },
      span('muted', sourceLabel(portItem.source)),
      previewUrl ? h('code', { class: 'ports-url trunc', title: previewUrl }, previewUrl) : null),
    hubLoopbackBlocked ? h('div', { class: 'ports-warn-note' },
      L('该服务仅绑定本机 127.0.0.1；从局域网/组网设备访问时请将开发服务改为监听 0.0.0.0。', 'Bound to 127.0.0.1 on host — bind dev server to 0.0.0.0 for LAN/overlay preview.')) : null,
    needsSshTunnel && tunnelCmd ? h('div', { class: 'ports-tunnel-box' },
      span('muted ports-tunnel-hint', L('远端仅监听 127.0.0.1，在本机终端运行以下转发后即可打开预览：', 'Bound to remote 127.0.0.1 — run this local tunnel first:')),
      h('code', { class: 'ports-tunnel-code mono' }, tunnelCmd)) : null,
    h('div', { class: 'ports-item-acts' },
      copyTunnelBtn,
      openLink),
  );
}

function renderPortsPopoverCard(sid) {
  const s = S.sessions.get(sid);
  const hid = s ? hostOf(s) : 'local';
  const hostLbl = isRemoteHost(hid) ? hostDisplayName(hid) : L('本机', 'Local');
  const entry = getOrCreatePortEntry(sid);
  const data = entry.data;
  const ports = Array.isArray(data?.ports) ? data.ports : [];

  const head = h('div', { class: 'ports-pop-head' },
    h('div', { class: 'row-nowrap', style: 'gap:6px;min-width:0' },
      portsPlugIconSvg(14),
      span('ports-pop-title', L('开发端口探测与预览', 'Dev Ports & Preview')),
      span('tag mono', hostLbl)),
    h('div', { class: 'row-nowrap', style: 'gap:4px;flex-shrink:0' },
      btn(L('刷新', 'Refresh'), {
        cls: 'ghost xs',
        disabled: entry.loading,
        onclick: () => fetchSessionPorts(sid, { refresh: true }),
      }),
      h('button', {
        type: 'button',
        class: 'mute-close',
        'aria-label': L('关闭端口面板', 'Close ports popover'),
        onclick: () => closePortsPopover(),
      }, '×')));

  let body;
  if (entry.loading && !data) {
    body = skeleton(3);
  } else if (entry.err && !data) {
    body = errorBanner(entry.err, L('重试', 'Retry'), () => fetchSessionPorts(sid, { refresh: true }));
  } else if (ports.length === 0) {
    body = h('div', { class: 'ports-empty' },
      h('strong', null, L('暂未探测到活跃开发端口', 'No active dev ports detected')),
      h('p', { class: 'muted' }, L(
        '当会话内启动 Vite / Next.js / FastAPI / Python http.server / Rust Web 等监听服务，或终端输出 http://localhost:<port> 时将自动识别。',
        'Listening TCP servers in this pane’s process tree or active http://localhost:<port> URLs in scrollback appear here automatically.',
      )));
  } else {
    body = h('div', { class: 'ports-list' },
      ports.map((p) => renderPortRow(p, data)));
  }

  return h('div', {
    class: 'ports-pop',
    role: 'dialog',
    'aria-label': L('活跃开发端口', 'Active dev ports'),
  }, head, body);
}

function buildPortsButtonInner(sid) {
  const entry = portsStateMap.get(sid);
  const count = Array.isArray(entry?.data?.ports) ? entry.data.ports.length : 0;
  const deskText = count > 0 ? L(`端口 · ${count}`, `Ports · ${count}`) : L('端口', 'Ports');
  return [
    count > 0 ? h('i', { class: 'dot dot-online ws-ports-dot' }) : portsPlugIconSvg(14),
    span('ws-lbl-desk tabular', deskText),
    count > 0 ? span('ws-ico-mob ports-mob-ico', portsPlugIconSvg(14)) : null,
    span(`ws-ports-cnt tabular${count > 0 ? '' : ' ws-hidden'}`, count > 0 ? String(count) : ''),
  ].filter(Boolean);
}

function patchPortsDom(sid) {
  if (!sid || typeof document === 'undefined') return;
  const wrap = document.querySelector(`.ws-ports-wrap[data-sid="${CSS.escape(sid)}"]`);
  if (!wrap) return;
  const btnEl = wrap.querySelector('.ws-ports-btn');
  const entry = portsStateMap.get(sid);
  const count = Array.isArray(entry?.data?.ports) ? entry.data.ports.length : 0;
  const isOpen = openPortsSid === sid;
  if (btnEl) {
    btnEl.classList.toggle('on', isOpen);
    btnEl.classList.toggle('has-ports', count > 0);
    btnEl.setAttribute('aria-expanded', isOpen ? 'true' : 'false');
    btnEl.replaceChildren(...buildPortsButtonInner(sid));
  }
  const existingPop = wrap.querySelector('.ports-pop');
  const existingBackdrop = wrap.querySelector('.ports-backdrop');
  existingPop?.remove();
  existingBackdrop?.remove();
  if (isOpen) {
    wrap.appendChild(h('div', {
      class: 'ports-backdrop',
      onclick: () => closePortsPopover(),
    }));
    wrap.appendChild(renderPortsPopoverCard(sid));
  }
}

export function togglePortsPopover(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  ensureDismissListeners();
  if (openPortsSid === sid) {
    closePortsPopover();
    return;
  }
  const prev = openPortsSid;
  openPortsSid = sid;
  if (prev && prev !== sid) patchPortsDom(prev);
  patchPortsDom(sid);
  fetchSessionPorts(sid, { refresh: false });
}

export function getSessionPortsCount(sessionId) {
  const entry = portsStateMap.get(sessionId);
  return Array.isArray(entry?.data?.ports) ? entry.data.ports.length : 0;
}

export function buildPortsHeaderControl(s) {
  ensureDismissListeners();
  const sid = s.session_id;
  const entry = portsStateMap.get(sid);
  const count = Array.isArray(entry?.data?.ports) ? entry.data.ports.length : 0;
  const isOpen = openPortsSid === sid;

  const btnEl = h('button', {
    type: 'button',
    class: `btn sm ws-ports-btn${isOpen ? ' on' : ''}${count > 0 ? ' has-ports' : ''}`,
    'data-action': 'session-ports',
    'aria-haspopup': 'dialog',
    'aria-expanded': isOpen ? 'true' : 'false',
    'aria-label': L('查看开发端口与预览入口', 'Inspect active dev ports & preview links'),
    title: L('自动探测当前会话监听中的本地/远端开发端口并一键打开预览或复制 SSH 隧道', 'Auto-discover local/remote listening dev ports with 1-click preview & SSH tunnel'),
    onclick: () => togglePortsPopover(sid),
  }, ...buildPortsButtonInner(sid));

  const wrap = h('div', {
    class: 'ws-ports-wrap',
    'data-sid': sid,
  }, btnEl);

  if (isOpen) {
    wrap.appendChild(h('div', {
      class: 'ports-backdrop',
      onclick: () => closePortsPopover(),
    }));
    wrap.appendChild(renderPortsPopoverCard(sid));
  }
  return wrap;
}
