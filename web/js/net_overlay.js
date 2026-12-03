// starfane web console — Heterogeneous Overlay Networking & Remote-Desktop Bridge Diagnostic Modal
import { L } from './i18n.js';
import { ago, btn, copyText, errText, errorBanner, h, skeleton, span, toast } from './dom.js';
import { probeNetworkApi } from './api.js';
import { APP, S, UI } from './store.js';

const MODAL_ID = 'net-overlay-modal';

const NET_STATE = {
  open: false,
  loading: false,
  error: '',
  report: null,
  filter: 'all', // 'all' | 'overlay' | 'bridge'
  expandedSnippets: new Set(['easytier', 'todesk']),
};

function ensureDialog() {
  let dlg = document.getElementById(MODAL_ID);
  if (dlg) return dlg;
  dlg = h('dialog', {
    id: MODAL_ID,
    class: 'modal net-overlay-modal',
    'aria-label': L('组网与远控接入', 'Network & Remote Bridge'),
  });
  dlg.addEventListener('click', (e) => {
    if (e.target === dlg) closeNetOverlayModal();
  });
  dlg.addEventListener('close', () => {
    NET_STATE.open = false;
  });
  document.body.appendChild(dlg);
  return dlg;
}

export function isNetOverlayModalOpen() {
  return NET_STATE.open;
}

export function closeNetOverlayModal() {
  NET_STATE.open = false;
  const dlg = document.getElementById(MODAL_ID);
  if (dlg?.open) {
    if (typeof dlg.close === 'function') {
      dlg.close();
    } else {
      dlg.removeAttribute('open');
    }
  }
}

export async function refreshNetProbe(force = false) {
  if (NET_STATE.loading) return;
  NET_STATE.loading = true;
  NET_STATE.error = '';
  renderNetOverlayModal();
  try {
    const rep = await probeNetworkApi({ refresh: force });
    NET_STATE.report = rep || null;
    if (force) {
      toast(L('已完成本机组网与远控环境重新探测', 'Network & remote bridge probe refreshed'), 'ok');
    }
  } catch (e) {
    NET_STATE.error = errText(e);
  } finally {
    NET_STATE.loading = false;
    renderNetOverlayModal();
  }
}

export function openNetOverlayModal() {
  if (UI.muteMenu) UI.muteMenu = false;
  if (UI.themeMenu) UI.themeMenu = false;
  if (UI.slash?.open && APP.closeSlashMenu) APP.closeSlashMenu();
  const mainModal = document.getElementById('modal');
  if (mainModal?.open && APP.closeModal) {
    APP.closeModal();
  }
  NET_STATE.open = true;
  const dlg = ensureDialog();
  if (!dlg.open) {
    if (typeof dlg.showModal === 'function') {
      dlg.showModal();
    } else {
      dlg.setAttribute('open', '');
    }
  }
  renderNetOverlayModal();
  refreshNetProbe(!NET_STATE.report);
}

function statusPillForEntry(entry) {
  if (entry.running) {
    const ifacePart = Array.isArray(entry.interfaces) && entry.interfaces.length
      ? ` · ${entry.interfaces.join(', ')}`
      : '';
    return span('net-ov-badge is-running', L(`运行中${ifacePart}`, `Active${ifacePart}`));
  }
  if (entry.installed) {
    return span('net-ov-badge is-installed', L('已安装', 'Installed'));
  }
  return span('net-ov-badge is-idle', L('未安装 · 可配模板', 'Template Ready'));
}

function renderReachableUrlsSection(rep) {
  const urls = Array.isArray(rep?.reachable_urls) ? rep.reachable_urls : [];
  if (!urls.length) return null;

  // Sort overlay addresses first, then LAN, then loopback so live overlay IPs stand out immediately.
  const prio = (k) => {
    if (k === 'easytier' || k === 'tailscale' || k === 'zerotier' || k === 'wireguard') return 0;
    if (k === 'lan') return 1;
    if (k === 'loopback') return 2;
    return 3;
  };
  const sorted = [...urls].sort((a, b) => prio(a.kind) - prio(b.kind));

  return h('section', { class: 'net-ov-sec' },
    h('div', { class: 'net-ov-sec-head' },
      h('span', { class: 'sec-h', style: 'margin:0' }, L('本机可达控制台地址与活跃网卡', 'Reachable Console URLs & Active Interfaces')),
      span('muted net-ov-sub', L(`共检测到 ${sorted.length} 个入口`, `${sorted.length} endpoints detected`))),
    h('div', { class: 'net-ov-url-list' },
      sorted.map((item) => {
        const isOverlay = prio(item.kind) === 0;
        const copyBtn = h('button', {
          type: 'button',
          class: 'btn xs ghost',
          onclick: (ev) => copyText(item.url, ev.currentTarget),
        }, L('复制链接', 'Copy URL'));
        return h('div', { class: `net-ov-url-row${isOverlay ? ' is-overlay' : ''}` },
          h('div', { class: 'net-ov-url-main' },
            h('div', { class: 'row', style: 'gap:6px' },
              span(`tag net-ov-kind-${item.kind || 'other'}`, item.label || item.interface || 'net'),
              h('code', { class: 'net-ov-url-code' }, item.url),
              item.requires_bind_wildcard
                ? span('net-ov-badge is-warn', L('需设 bind = "0.0.0.0"', 'Needs bind = "0.0.0.0"'))
                : span('net-ov-badge is-running', L('可直接访问', 'Reachable'))),
          ),
          h('div', { class: 'net-ov-url-acts' }, copyBtn));
      })));
}

function renderProviderCard(entry, isBridge) {
  const snippetOpen = NET_STATE.expandedSnippets.has(entry.id);
  const tomlText = String(entry.suggested_config_toml || '').trim();
  const addrs = Array.isArray(entry.addresses) ? entry.addresses : [];
  const consoleUrls = Array.isArray(entry.console_urls) ? entry.console_urls : [];

  const copyTomlBtn = h('button', {
    type: 'button',
    class: 'btn xs',
    onclick: (ev) => copyText(tomlText, ev.currentTarget),
  }, isBridge ? L('复制 [[nodes]] 配置', 'Copy [[nodes]] TOML') : L('复制 [web] 配置', 'Copy [web] TOML'));

  const toggleBtn = h('button', {
    type: 'button',
    class: 'btn xs ghost',
    'aria-expanded': snippetOpen ? 'true' : 'false',
    onclick: () => {
      if (NET_STATE.expandedSnippets.has(entry.id)) {
        NET_STATE.expandedSnippets.delete(entry.id);
      } else {
        NET_STATE.expandedSnippets.add(entry.id);
      }
      renderNetOverlayModal();
    },
  }, snippetOpen ? L('收起 TOML', 'Hide TOML') : L('查看 TOML', 'Show TOML'));

  return h('article', {
    class: `net-ov-card${entry.running ? ' is-active' : ''}`,
    'data-net-id': entry.id,
  },
  h('div', { class: 'net-ov-card-top' },
    h('div', { class: 'net-ov-card-title-row' },
      h('strong', { class: 'net-ov-card-name' }, entry.name),
      statusPillForEntry(entry),
      entry.preset_enabled
        ? span('net-ov-badge is-preset', L('当前已启用预设', 'Preset Enabled'))
        : null),
    h('div', { class: 'net-ov-card-acts' }, toggleBtn, copyTomlBtn)),
  addrs.length
    ? h('div', { class: 'net-ov-addr-row' },
      addrs.map((addr) => h('code', { class: 'net-ov-ip-pill' }, addr)),
      consoleUrls.map((u) => h('button', {
        type: 'button',
        class: 'btn xs ghost mono net-ov-url-chip',
        title: L('点击复制该组网控制台访问链接', 'Click to copy overlay console URL'),
        onclick: (ev) => copyText(u, ev.currentTarget),
      }, u)))
    : null,
  entry.detail ? h('p', { class: 'net-ov-detail' }, entry.detail) : null,
  snippetOpen && tomlText
    ? h('pre', { class: 'code-block net-ov-pre mono' }, tomlText)
    : null);
}

function renderCustomBridgeTemplateCard() {
  const customId = 'custom_bridge';
  const open = NET_STATE.expandedSnippets.has(customId);
  const snippet = [
    '[[nodes]]',
    'id = "custom-relay-host"',
    'display_name = "自定义桥接主机"',
    'kind = "bridge"',
    'bridge_provider = "custom"',
    '# {cmd} 占位符（或缺省追加末尾参数）用于执行远端 POSIX shell 命令；永不在本机经 shell 二次拼接',
    'exec_cmd = ["/usr/local/bin/my-terminal-relay", "--target", "prod-box", "{cmd}"]',
    '# 可选：未配置 push_cmd / pull_cmd 时自动启用 ≤4MiB 分块 Base64 + SHA-256 校验传输',
    '# push_cmd = ["/usr/local/bin/my-relay-cp", "{src}", "prod-box:{dst}"]',
    '# pull_cmd = ["/usr/local/bin/my-relay-cp", "prod-box:{src}", "{dst}"]',
  ].join('\n');

  return h('article', { class: 'net-ov-card', 'data-net-id': customId },
    h('div', { class: 'net-ov-card-top' },
      h('div', { class: 'net-ov-card-title-row' },
        h('strong', { class: 'net-ov-card-name' }, L('通用自定义中继 (Custom Bridge)', 'Custom Command Bridge')),
        span('net-ov-badge is-installed', 'kind = "bridge"')),
      h('div', { class: 'net-ov-card-acts' },
        h('button', {
          type: 'button',
          class: 'btn xs ghost',
          onclick: () => {
            if (open) NET_STATE.expandedSnippets.delete(customId);
            else NET_STATE.expandedSnippets.add(customId);
            renderNetOverlayModal();
          },
        }, open ? L('收起 TOML', 'Hide TOML') : L('查看 TOML', 'Show TOML')),
        h('button', {
          type: 'button',
          class: 'btn xs',
          onclick: (ev) => copyText(snippet, ev.currentTarget),
        }, L('复制 [[nodes]] 配置', 'Copy [[nodes]] TOML')))),
    h('p', { class: 'net-ov-detail' }, L(
      '完整复用 starfane-tmux 会话发现、Zellij 适配、7 点安全门控输入注入、休眠唤醒与远端文件安全预览。',
      'Reuses full starfane-tmux discovery, Zellij support, 7-point gate injection, suspend/wake, and remote file preview.',
    )),
    open ? h('pre', { class: 'code-block net-ov-pre mono' }, snippet) : null);
}

export function renderNetOverlayModal() {
  if (!NET_STATE.open) return;
  const dlg = ensureDialog();
  const rep = NET_STATE.report;
  const web = rep?.web;
  const overlays = Array.isArray(rep?.overlays) ? rep.overlays : [];
  const bridges = Array.isArray(rep?.remote_clients) ? rep.remote_clients : [];

  const head = h('div', { class: 'modal-head net-ov-head' },
    h('div', { class: 'net-ov-head-left' },
      h('h3', null, L('组网与远控接入', 'Network & Remote Bridge')),
      rep?.probed_at_ms
        ? span('muted net-ov-ts', L(`只读探测于 ${ago(rep.probed_at_ms)}`, `Probed ${ago(rep.probed_at_ms)}`))
        : null),
    h('div', { class: 'row', style: 'gap:6px' },
      btn(NET_STATE.loading ? L('探测中…', 'Probing…') : L('重新探测', 'Re-probe'), {
        cls: 'sm ghost',
        disabled: NET_STATE.loading,
        onclick: () => refreshNetProbe(true),
      }),
      h('button', {
        type: 'button',
        class: 'mute-close',
        title: L('关闭 (Esc)', 'Close (Esc)'),
        'aria-label': L('关闭', 'Close'),
        onclick: closeNetOverlayModal,
      }, '×')));

  let bodyKids;
  if (NET_STATE.loading && !rep) {
    bodyKids = [
      skeleton(3),
      skeleton(4),
    ];
  } else if (NET_STATE.error && !rep) {
    bodyKids = [
      errorBanner(
        L(`组网环境探测失败：${NET_STATE.error}`, `Network probe failed: ${NET_STATE.error}`),
        L('重试', 'Retry'),
        () => refreshNetProbe(true),
      ),
    ];
  } else if (rep) {
    const bindSummary = `${web?.bind || '127.0.0.1'}:${web?.port || 27418}`;
    const presetsTxt = (web?.active_presets || []).length
      ? web.active_presets.join(', ')
      : L('未启用预设（仅回环）', 'loopback only');
    const bindWarnSnippet = `[web]\nbind = "0.0.0.0"\nport = ${web?.port || 27418}\nauth_enabled = true\npresets = ["easytier", "tailscale", "zerotier", "wireguard"]`;

    const filterTabs = [
      ['all', L('全部视图', 'All')],
      ['overlay', L(`异构组网预设 (${overlays.length})`, `Overlay Presets (${overlays.length})`)],
      ['bridge', L(`远控传输桥接 (${bridges.length + 1})`, `Remote Bridges (${bridges.length + 1})`)],
    ];

    bodyKids = [
      NET_STATE.error
        ? errorBanner(
          L(`刷新提示：${NET_STATE.error}`, `Refresh error: ${NET_STATE.error}`),
          L('重试', 'Retry'),
          () => refreshNetProbe(true),
        )
        : null,
      h('div', { class: 'net-ov-gate-bar' },
        h('div', { class: 'net-ov-gate-meta' },
          span('tag mono', `bind ${bindSummary}`),
          web?.auth_enabled ?? S.authEnabled
            ? span('net-ov-badge is-running', L('Token 认证已开启', 'Auth Enabled'))
            : span('net-ov-badge is-warn', L('免密模式（frp / Cloudflare 隧道将强制拦截）', 'Auth Off (Public tunnels blocked)')),
          span('muted net-ov-presets-lbl', L(`已激活预设：${presetsTxt}`, `Active presets: ${presetsTxt}`))),
        web?.bind_loopback_only
          ? h('div', { class: 'net-ov-bind-tip' },
            span('muted', L(
              '当前仅监听 127.0.0.1；若需从手机或其他组网节点通过 EasyTier / Tailscale / ZeroTier 访问本控制台，请在 ~/.config/starfane/config.toml 中设置 bind = "0.0.0.0"：',
              'Currently bound to 127.0.0.1; set bind = "0.0.0.0" in ~/.config/starfane/config.toml to allow overlay peers:',
            )),
            h('button', {
              type: 'button',
              class: 'btn xs ghost',
              onclick: (ev) => copyText(bindWarnSnippet, ev.currentTarget),
            }, L('复制跨网开放配置', 'Copy Multi-Preset [web]')))
          : null),
      renderReachableUrlsSection(rep),
      h('div', { class: 'row', style: 'justify-content:space-between;align-items:center' },
        h('div', { class: 'view-seg', role: 'tablist', 'aria-label': L('接入类型筛选', 'Filter category') },
          filterTabs.map(([id, lbl]) => h('button', {
            type: 'button',
            role: 'tab',
            class: NET_STATE.filter === id ? 'on' : '',
            'aria-selected': NET_STATE.filter === id ? 'true' : 'false',
            onclick: () => {
              NET_STATE.filter = id;
              renderNetOverlayModal();
            },
          }, lbl))),
        span('muted net-ov-sub', L('配置文件路径：~/.config/starfane/config.toml', 'Config path: ~/.config/starfane/config.toml'))),
      NET_STATE.filter !== 'bridge'
        ? h('section', { class: 'net-ov-sec' },
          h('div', { class: 'net-ov-sec-head' },
            h('span', { class: 'sec-h', style: 'margin:0' }, L('异构组网与受控反向隧道 ([web].presets)', 'Overlay Networks & Reverse Tunnels ([web].presets)')),
            span('muted net-ov-sub', L('支持 EasyTier / Tailscale / Headscale / ZeroTier / WireGuard / Cloudflare Tunnel / frp', 'Zero-config CIDR & Host gate presets'))),
          h('div', { class: 'net-ov-grid' },
            overlays.map((entry) => renderProviderCard(entry, false))))
        : null,
      NET_STATE.filter !== 'overlay'
        ? h('section', { class: 'net-ov-sec' },
          h('div', { class: 'net-ov-sec-head' },
            h('span', { class: 'sec-h', style: 'margin:0' }, L('消费级远控与通用传输桥接节点 ([[nodes]] kind = "bridge")', 'Remote-Desktop & Command Bridge Nodes ([[nodes]] kind = "bridge")')),
            span('muted net-ov-sub', L('适配 ToDesk / 向日葵 / UU远程 / cloudflared / frp，无 scp 时自动走 Base64 + SHA-256', 'Auto Base64 + SHA-256 fallback when push_cmd/pull_cmd omitted'))),
          h('div', { class: 'net-ov-grid' },
            ...bridges.map((entry) => renderProviderCard(entry, true)),
            renderCustomBridgeTemplateCard()))
        : null,
    ];
  } else {
    bodyKids = [skeleton(3)];
  }

  const shell = h('div', { class: 'modal-shell net-overlay-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    head,
    h('div', { class: 'modal-body stack' }, ...bodyKids),
    h('div', { class: 'modal-foot' },
      btn(L('关闭', 'Close'), { cls: 'ghost', onclick: closeNetOverlayModal })));

  dlg.replaceChildren(shell);
}
