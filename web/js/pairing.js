// starfane web console — Mobile QR Code & 6-Digit Short-Code Quick Pairing UI
import { TOKEN_KEY } from './constants.js';
import { L, getLang } from './i18n.js';
import { $, btn, copyText, errText, field, h, span, toast } from './dom.js';
import { act, connectSSE, createPairTicketApi, loadAll, redeemPairTicketApi } from './api.js';
import { APP, S, UI, draft, enc } from './store.js';

const SVG_NS = 'http://www.w3.org/2000/svg';
const REFRESH_THRESHOLD_MS = 15_000;

let pairTickTimer = 0;
let pairReqSeq = 0;

export function qrMiniIcon(size = 15) {
  const mk = (tag, attrs) => {
    const el = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, String(v));
    return el;
  };
  const svg = mk('svg', {
    class: 'top-pair-ico',
    viewBox: '0 0 24 24',
    width: size,
    height: size,
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.9',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  });
  [
    mk('rect', { x: 3, y: 3, width: 7, height: 7, rx: 1.3 }),
    mk('rect', { x: 14, y: 3, width: 7, height: 7, rx: 1.3 }),
    mk('rect', { x: 3, y: 14, width: 7, height: 7, rx: 1.3 }),
    mk('path', { d: 'M14 14h3v3h-3zM20 14v3M14 20h3M20 20h.01' }),
  ].forEach((n) => svg.appendChild(n));
  return svg;
}

function friendlyRedeemError(err) {
  if (!err) return L('配对验证失败', 'Pairing verification failed');
  if (err.status === 429 || err.code === 'too_many_requests') {
    return L(
      '尝试次数过多，当前 IP 已触发防暴力破解保护，请 60 秒后再试。',
      'Too many failed attempts — rate-limited for 60 seconds.',
    );
  }
  if (err.status === 410 || err.code === 'ticket_gone') {
    return L(
      '该配对码或二维码已被使用、已过期或因多次输错自动失效，请在电脑端刷新配对码。',
      'This pairing code or QR link was already used, expired, or invalidated. Refresh it on desktop.',
    );
  }
  if (err.status === 404 || err.code === 'not_found') {
    return L(
      '6 位配对码无效，请核对电脑端显示的最新配对码（输错 5 次将自动失效）。',
      'Invalid 6-digit pairing code. Check the active code on desktop (burns after 5 failed tries).',
    );
  }
  if (err.status === 403 || err.code === 'forbidden') {
    return L(
      '当前网络地址未被 AccessGate 放行，请通过允许的局域网或组网地址访问。',
      'Access denied by AccessGate IP/Host policy.',
    );
  }
  return errText(err);
}

/**
 * Inspect `?pair=<secret>` at boot, strip it from the URL bar immediately via
 * `history.replaceState` so secrets never linger in browser history, and redeem once.
 */
export async function consumeBootPairParam() {
  let pairSecret = '';
  try {
    const u = new URL(location.href);
    pairSecret = (u.searchParams.get('pair') || '').trim();
    if (!pairSecret) return false;
    u.searchParams.delete('pair');
    history.replaceState(null, '', u.pathname + u.search + u.hash);
  } catch (err) {
    console.debug('pair query param parse skipped:', err);
    return false;
  }

  try {
    const data = await redeemPairTicketApi({ secret: pairSecret });
    if (data?.auth_enabled !== false && data?.token) {
      localStorage.setItem(TOKEN_KEY, data.token);
    }
    UI.authPairErr = '';
    S.authNeeded = false;
    S.healthFails = 0;
    const msg = data?.auth_enabled === false
      ? L('扫码连接成功（当前控制台免令牌直连）', 'Connected via QR code (tokenless mode)')
      : data?.scope === 'viewer'
        ? L('扫码配对成功（已授予只读访问权限）', 'Mobile pairing complete (read-only viewer access)')
        : L('扫码配对成功，已自动登录控制台', 'Mobile pairing complete — signed in');
    toast(msg, 'ok');
    return true;
  } catch (err) {
    const msg = friendlyRedeemError(err);
    UI.authPairErr = msg;
    toast(msg, 'err');
    return false;
  }
}

function formatRemainClock(expiresMs, now = Date.now()) {
  const remSec = Math.max(0, Math.ceil(((expiresMs || 0) - now) / 1000));
  const mm = String(Math.floor(remSec / 60)).padStart(2, '0');
  const ss = String(remSec % 60).padStart(2, '0');
  return { remSec, clock: `${mm}:${ss}` };
}

function syncCountdownNodes() {
  if (UI.modal !== 'mobile-pair') {
    stopPairCountdownTimer();
    return;
  }
  const ticket = UI.pairTicket;
  if (!ticket?.expires_ms) return;
  const now = Date.now();
  const { remSec, clock } = formatRemainClock(ticket.expires_ms, now);
  const el = $('.pair-countdown');
  if (el) {
    el.textContent = remSec > 0
      ? L(`剩余 ${clock}`, `Expires in ${clock}`)
      : L('已过期 · 请刷新配对码', 'Expired · Refresh code');
    el.className = `pair-countdown mono tabular${remSec === 0 ? ' is-expired' : remSec <= 30 ? ' is-soon' : ''}`;
  }
  if (remSec === 0 && !UI.pairMarkedExpired) {
    UI.pairMarkedExpired = true;
    APP.schedule();
  }
}

function ensurePairCountdownTimer() {
  if (pairTickTimer) return;
  pairTickTimer = setInterval(syncCountdownNodes, 1000);
}

export function stopPairCountdownTimer() {
  if (pairTickTimer) {
    clearInterval(pairTickTimer);
    pairTickTimer = 0;
  }
}

export async function refreshPairTicket(opts = {}) {
  const seq = ++pairReqSeq;
  const scope = opts.tokenScope || UI.pairScope || 'admin';
  const explicitBase = opts.baseUrl !== undefined
    ? String(opts.baseUrl || '').trim()
    : (UI.pairBaseUrlManual ? draft('pair:baseUrl').trim() : '');

  UI.pairErr = '';
  UI.pairMarkedExpired = false;
  return act('pair:create', async () => {
    try {
      const created = await createPairTicketApi({
        ...(explicitBase ? { baseUrl: explicitBase } : {}),
        tokenScope: scope,
        ttlSecs: 180,
      });
      if (seq !== pairReqSeq) return created;
      UI.pairTicket = created;
      UI.pairScope = created?.scope || scope;
      UI.pairMarkedExpired = false;
      if (created?.base_url) {
        UI.drafts.set('pair:baseUrl', created.base_url);
      }
      ensurePairCountdownTimer();
      return created;
    } catch (err) {
      if (seq === pairReqSeq) {
        UI.pairErr = errText(err);
      }
      throw err;
    }
  });
}

export function openMobilePairModal() {
  if (UI.slash?.open) APP.closeSlashMenu?.();
  UI.themeMenu = false;
  UI.muteMenu = false;
  UI.mobileSessionsOpen = false;
  UI.mobileComposerToolsOpen = false;
  UI.modal = 'mobile-pair';
  UI.pairErr = '';
  ensurePairCountdownTimer();

  const cur = UI.pairTicket;
  const freshEnough = cur && cur.expires_ms && (cur.expires_ms - Date.now()) > REFRESH_THRESHOLD_MS;
  if (!freshEnough && !UI.busy.has('pair:create')) {
    refreshPairTicket();
  } else {
    APP.rerender();
  }
}

function parseSafeQrSvg(svgMarkup) {
  if (!svgMarkup || typeof svgMarkup !== 'string') return null;
  try {
    const doc = new DOMParser().parseFromString(svgMarkup, 'image/svg+xml');
    const root = doc.documentElement;
    if (!root || root.tagName.toLowerCase() !== 'svg') return null;
    if (root.querySelector('parsererror, script, foreignObject')) return null;
    const imported = document.importNode(root, true);
    imported.classList.add('pair-qr-svg');
    return imported;
  } catch (err) {
    console.warn('QR SVG parse failed:', err);
    return null;
  }
}

function isLoopbackBaseUrl(url) {
  try {
    const u = new URL(url);
    const hName = u.hostname.toLowerCase();
    return hName === '127.0.0.1' || hName === 'localhost' || hName === '::1' || hName === '[::1]';
  } catch (err) {
    console.debug('base URL parse skipped:', err);
    return false;
  }
}

export function computePairModalSig() {
  const t = UI.pairTicket;
  const expired = t?.expires_ms ? Date.now() >= t.expires_ms : false;
  return [
    'mobile-pair',
    getLang(),
    UI.busy.has('pair:create') ? 1 : 0,
    UI.pairScope || 'admin',
    UI.pairErr || '',
    t?.pair_id || '',
    t?.base_url || '',
    t?.scope || '',
    t?.auth_enabled === false ? 0 : 1,
    t?.viewer_available ? 1 : 0,
    expired ? 1 : 0,
  ].join('|');
}

export function pairModalBody(onClose) {
  const t = UI.pairTicket;
  const loading = UI.busy.has('pair:create');
  const activeScope = t?.scope || UI.pairScope || 'admin';
  const viewerAvail = Boolean(t?.viewer_available);
  const authEnabled = t ? Boolean(t.auth_enabled) : Boolean(S.authEnabled);
  const candidates = Array.isArray(t?.candidate_urls) ? t.candidate_urls : [];
  const detailsByUrl = new Map(
    (Array.isArray(t?.candidate_details) ? t.candidate_details : []).map((d) => [d.url, d]),
  );
  const curBase = draft('pair:baseUrl').trim() || t?.base_url || candidates[0] || location.origin;
  const curDetail = detailsByUrl.get(curBase);

  const applyCustomBase = () => {
    const nextUrl = draft('pair:baseUrl').trim();
    if (!nextUrl) {
      toast(L('请输入有效的 http(s):// 访问地址', 'Please enter a valid http(s):// base URL'), 'warn');
      return;
    }
    UI.pairBaseUrlManual = true;
    refreshPairTicket({ baseUrl: nextUrl, tokenScope: activeScope });
  };

  const selectOptions = [];
  for (const url of candidates) {
    const meta = detailsByUrl.get(url);
    const suffix = meta && meta.access_allowed === false
      ? L('（需放行 AccessGate）', ' (not in AccessGate)')
      : '';
    const label = meta?.label ? `${meta.label} · ${url}${suffix}` : `${url}${suffix}`;
    selectOptions.push(h('option', { value: url, selected: url === curBase }, label));
  }
  if (curBase && !candidates.includes(curBase)) {
    selectOptions.unshift(
      h('option', { value: curBase, selected: true }, `${L('自定义地址', 'Custom URL')} · ${curBase}`),
    );
  }

  const urlSelect = candidates.length > 0
    ? h('select', {
      class: 'inp mono pair-url-select',
      'aria-label': L('选择候选可达地址', 'Select reachable base URL'),
      onchange: (e) => {
        const val = e.target.value;
        UI.drafts.set('pair:baseUrl', val);
        UI.pairBaseUrlManual = true;
        refreshPairTicket({ baseUrl: val, tokenScope: activeScope });
      },
    }, ...selectOptions)
    : null;

  const urlInp = field('pair:baseUrl', {
    class: 'inp mono pair-url-inp',
    type: 'url',
    placeholder: 'http://10.144.144.2:27418',
    autocomplete: 'off',
  }, curBase);
  urlInp.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.isComposing) {
      e.preventDefault();
      applyCustomBase();
    }
  });

  const svgEl = t?.qr_svg ? parseSafeQrSvg(t.qr_svg) : null;
  const { remSec, clock } = formatRemainClock(t?.expires_ms || 0);
  const expired = Boolean(t?.expires_ms && remSec === 0);

  return h('div', { class: 'modal-shell pair-modal-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head row', style: 'justify-content:space-between' },
      h('div', { class: 'row', style: 'gap:8px' },
        qrMiniIcon(17),
        h('h3', null, L('移动端扫码 / 短码快速配对', 'Mobile QR & Short-Code Pairing'))),
      h('button', {
        type: 'button',
        class: 'btn ghost sm modal-x-btn',
        'aria-label': L('关闭', 'Close'),
        onclick: onClose,
      }, '×')),
    h('div', { class: 'modal-body stack pair-modal-body' },
      !authEnabled
        ? h('div', { class: 'callout pair-tokenless-note' },
          L(
            '当前控制台未启用访问令牌（auth_enabled = false，由 AccessGate IP/组网白名单保护）。其他机器在同一白名单（如 EasyTier / allow_tailscale）内可直接打开控制台；若跨网段/多人共享，建议开启 [web].auth_enabled = true 并保持持久化配对令牌。',
            'Token authentication is disabled (auth_enabled = false; gated by AccessGate IP/CIDR allowlist). Devices in the allowlist (e.g. EasyTier / allow_tailscale) can open the console directly; for shared or cross-network setups, enable [web].auth_enabled = true.',
          ))
        : null,
      curDetail && curDetail.access_allowed === false
        ? h('div', { class: 'callout warn pair-accessgate-note' },
          curDetail.kind === 'tailscale'
            ? L(
              '提示：当前 Tailscale 地址（100.64.0.0/10）尚未被 AccessGate 放行。请在 config.toml 的 [web] 下设置 allow_tailscale = true（或将对应 IP 加入 allowed_cidrs），重启生效。',
              'Note: This Tailscale address (100.64.0.0/10) is currently blocked by AccessGate. Set allow_tailscale = true (or add it to allowed_cidrs) under [web] in config.toml.',
            )
            : L(
              `提示：所选地址「${curDetail.label || curBase}」不在当前 AccessGate 白名单（[web].allow_easytier / allow_tailscale / allowed_cidrs）内，其他设备访问将返回 403。`,
              `Note: "${curDetail.label || curBase}" is not allowed by AccessGate ([web].allow_easytier / allow_tailscale / allowed_cidrs); remote clients will receive HTTP 403.`,
            ))
        : null,
      isLoopbackBaseUrl(curBase)
        ? h('div', { class: 'callout warn pair-loopback-note' },
          t?.bind_loopback_only
            ? L(
              '提示：当前监听与配对地址为 127.0.0.1（仅本机可达）。如需局域网或 EasyTier/Tailscale 手机直连，请将 config.toml 中 web.bind 设为 "0.0.0.0" 或组网 IP，并在下方选择可达地址。',
              'Note: Currently bound to 127.0.0.1 (loopback-only). Set web.bind = "0.0.0.0" or your overlay IP in config.toml for mobile access.',
            )
            : L(
              '提示：127.0.0.1 仅本机浏览器可达，手机扫码请从下方切换为局域网或组网 IP 地址。',
              'Note: 127.0.0.1 is only reachable on this machine. Switch to a LAN or overlay IP below for mobile scanning.',
            ))
        : null,
      h('div', { class: 'pair-controls-grid' },
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl' }, L('手机可达控制台地址（切换自动重绘二维码）', 'Reachable Console Base URL')),
          urlSelect,
          h('div', { class: 'pair-url-edit-row' },
            urlInp,
            btn(L('应用地址', 'Apply URL'), {
              cls: 'sm',
              disabled: loading,
              onclick: applyCustomBase,
            }))),
        authEnabled
          ? h('div', { class: 'stack-xs' },
            h('label', { class: 'lbl' }, L('配对令牌权限范围', 'Token Scope')),
            h('div', { class: 'chip-row pair-scope-row' },
              h('button', {
                type: 'button',
                class: `chip sp-host-chip${activeScope === 'admin' ? ' on' : ''}`,
                disabled: loading,
                onclick: () => {
                  if (activeScope === 'admin') return;
                  UI.pairScope = 'admin';
                  refreshPairTicket({ baseUrl: curBase, tokenScope: 'admin' });
                },
              }, L('管理员完整控制', 'Admin Full Control')),
              h('button', {
                type: 'button',
                class: `chip sp-host-chip${activeScope === 'viewer' ? ' on' : ''}${!viewerAvail ? ' is-disallowed' : ''}`,
                disabled: loading || !viewerAvail,
                title: viewerAvail
                  ? L('授予已配置的 read_only 只读访客令牌（仅可查看，禁止执行写操作）', 'Grant configured read-only viewer token (GET only, blocks writes)')
                  : L('尚未在 config.toml 配置 [[web.scoped_tokens]] read_only = true 只读令牌', 'Configure a read_only = true entry under [[web.scoped_tokens]] in config.toml to enable viewer pairing'),
                onclick: () => {
                  if (!viewerAvail || activeScope === 'viewer') return;
                  UI.pairScope = 'viewer';
                  refreshPairTicket({ baseUrl: curBase, tokenScope: 'viewer' });
                },
              }, L('只读令牌', 'Read-Only Viewer'))))
          : null),
      UI.pairErr ? h('div', { class: 'callout err' }, UI.pairErr) : null,
      h('div', { class: 'pair-main-grid' },
        h('div', { class: 'pair-qr-card' },
          h('div', { class: `pair-qr-frame${expired ? ' is-expired' : ''}` },
            svgEl || h('div', { class: 'pair-qr-placeholder muted' },
              loading ? L('正在生成二维码…', 'Generating QR…') : L('暂无二维码', 'No QR available'))),
          h('div', { class: 'pair-qr-foot' },
            span('muted pair-qr-caption', L('手机相机扫码免输密码直连', 'Scan with phone camera to sign in')),
            t?.pair_url
              ? h('button', {
                type: 'button',
                class: 'btn xs ghost',
                onclick: (e) => copyText(t.pair_url, e.currentTarget),
              }, L('复制配对链接', 'Copy Link'))
              : null)),
        h('div', { class: 'pair-code-card' },
          h('div', { class: 'row', style: 'justify-content:space-between;align-items:center' },
            span('pair-code-lbl', L('一次性 6 位数字配对码', 'One-Time 6-Digit Short Code')),
            t
              ? h('span', {
                class: `pair-countdown mono tabular${expired ? ' is-expired' : remSec <= 30 ? ' is-soon' : ''}`,
              }, expired ? L('已过期 · 请刷新配对码', 'Expired · Refresh code') : L(`剩余 ${clock}`, `Expires in ${clock}`))
              : null),
          h('div', { class: 'pair-code-display-row' },
            h('div', { class: `pair-short-code mono tabular${expired ? ' is-expired' : ''}` },
              t?.formatted_code || '--- ---'),
            t?.code
              ? h('button', {
                type: 'button',
                class: 'btn sm',
                onclick: (e) => copyText(t.code, e.currentTarget),
              }, L('复制短码', 'Copy Code'))
              : null),
          h('div', { class: 'pair-steps muted' },
            h('div', null, L('方式一：直接用手机系统相机扫描左侧二维码自动登录。', '1. Scan the QR code with your phone camera for instant sign-in.')),
            h('div', null, L('方式二：手机浏览器打开上方控制台地址，输入此 6 位配对码。', '2. Or open the base URL on mobile and enter this 6-digit code.')),
            h('div', { class: 'dim' }, L('安全策略：单次兑换即焚 · 输错 5 次自动作废 · URL 自动抹除密钥', 'Single-use ticket · Auto-burns after 5 wrong guesses · URL secret stripped'))),
          h('div', { class: 'row pair-refresh-row' },
            btn(L('刷新配对码', 'Refresh Code'), {
              cls: 'primary sm',
              busyKey: 'pair:create',
              onclick: () => refreshPairTicket({ baseUrl: curBase, tokenScope: activeScope }),
            }),
            activeScope === 'viewer'
              ? span('tag ok', L('当前：只读访客权限', 'Scope: Read-Only Viewer'))
              : authEnabled
                ? span('tag', L('当前：管理员完整控制', 'Scope: Admin'))
                : span('tag warn', L('免令牌模式', 'Tokenless Mode')))))),
    h('div', { class: 'modal-foot' },
      btn(L('完成', 'Done'), { cls: 'ghost', onclick: onClose })));
}

// ---------------------------------------------------------------------------
// Two-Way Auth / Token Gate Modal (`S.authNeeded === true`)
// ---------------------------------------------------------------------------

function formatSixDigitDraft(raw) {
  const digits = String(raw || '').replace(/\D+/g, '').slice(0, 6);
  return digits.length > 3 ? `${digits.slice(0, 3)}-${digits.slice(3)}` : digits;
}

export function computeAuthModalSig() {
  return [
    'auth',
    getLang(),
    UI.busy.has('pair:redeem') ? 1 : 0,
    UI.authPairErr || '',
    UI.open.has('auth:rawToken') ? 1 : 0,
  ].join('|');
}

export function authPairModalBody() {
  const submitShortCode = () => {
    const digits = String(draft('auth:pairCode') || '').replace(/\D+/g, '');
    if (digits.length !== 6) {
      UI.authPairErr = L('请输入完整的 6 位数字配对码', 'Please enter all 6 digits of the pairing code');
      APP.schedule();
      return;
    }
    UI.authPairErr = '';
    act('pair:redeem', async () => {
      try {
        const res = await redeemPairTicketApi({ code: digits });
        if (res?.auth_enabled !== false && res?.token) {
          localStorage.setItem(TOKEN_KEY, res.token);
        }
        UI.drafts.delete('auth:pairCode');
        UI.authPairErr = '';
        S.authNeeded = false;
        S.healthFails = 0;
        connectSSE({ force: true });
        loadAll();
        toast(
          res?.scope === 'viewer'
            ? L('配对成功（只读访问权限）', 'Paired with read-only access')
            : L('配对成功，已连接控制台', 'Paired — signed in to console'),
          'ok',
        );
        return res;
      } catch (err) {
        UI.authPairErr = friendlyRedeemError(err);
        APP.schedule();
        return undefined;
      }
    });
  };

  const saveRawToken = () => {
    const t = draft('auth:token').trim();
    if (!t) {
      toast(L('请输入访问令牌', 'Please enter a token'), 'warn');
      return;
    }
    localStorage.setItem(TOKEN_KEY, t);
    document.cookie = `starfane_token=${enc(t)}; path=/; SameSite=Lax; Max-Age=2592000`;
    UI.drafts.delete('auth:token');
    UI.authPairErr = '';
    S.authNeeded = false;
    S.healthFails = 0;
    connectSSE({ force: true });
    loadAll();
  };

  const codeInp = field('auth:pairCode', {
    class: 'inp mono tabular auth-pair-code-inp',
    type: 'text',
    inputmode: 'numeric',
    autocomplete: 'one-time-code',
    maxlength: '7',
    placeholder: '482-917',
    'aria-label': L('输入电脑端 6 位配对码', 'Enter 6-digit desktop pairing code'),
  });
  codeInp.addEventListener('input', (e) => {
    if (e.isComposing) return;
    const formatted = formatSixDigitDraft(codeInp.value);
    if (codeInp.value !== formatted) {
      codeInp.value = formatted;
    }
    UI.drafts.set('auth:pairCode', formatted);
    if (UI.authPairErr) {
      UI.authPairErr = '';
    }
  });
  codeInp.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.isComposing) {
      e.preventDefault();
      submitShortCode();
    }
  });

  const rawTokenInp = field('auth:token', {
    class: 'inp mono',
    type: 'password',
    placeholder: L('粘贴 starfane_token…', 'Paste starfane_token…'),
    autocomplete: 'off',
  });
  rawTokenInp.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.isComposing) {
      e.preventDefault();
      saveRawToken();
    }
  });

  const rawOpen = UI.open.has('auth:rawToken');

  return h('div', { class: 'modal-shell auth-modal-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('连接 Starfane 控制台', 'Connect to Starfane Console'))),
    h('div', { class: 'modal-body stack' },
      h('div', { class: 'auth-pair-card stack-sm' },
        h('div', { class: 'row', style: 'justify-content:space-between;align-items:center' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('输入电脑端 6 位配对码', 'Enter 6-Digit Pairing Code')),
          span('tag ok', L('推荐 · 单次有效', 'Recommended · One-time'))),
        h('p', { class: 'muted auth-pair-desc' },
          L(
            '在电脑端已登录控制台右上角点击「扫码配对」，输入屏幕上的 6 位数字配对码（或直接用手机相机扫码登录）。',
            'Click "Pair" in the topbar on your desktop console and enter the 6-digit code shown (or scan the QR code directly).',
          )),
        h('div', { class: 'auth-pair-inp-row' },
          codeInp,
          btn(L('验证配对码', 'Verify & Sign In'), {
            cls: 'primary auth-pair-submit',
            busyKey: 'pair:redeem',
            onclick: submitShortCode,
          })),
        UI.authPairErr ? h('div', { class: 'callout err auth-pair-err' }, UI.authPairErr) : null),
      h('details', {
        class: 'auth-raw-details',
        'data-k': 'auth:rawToken',
        ...(rawOpen ? { open: true } : {}),
      },
      h('summary', null, L('使用原始访问令牌（Bearer Token）登录', 'Sign in with raw Bearer Token')),
      h('div', { class: 'stack-sm auth-raw-body' },
        h('p', { class: 'muted', style: 'font-size:12.5px' },
          L('粘贴本地 daemon 生成的 token（位于 ', 'Paste the token generated by your local daemon (at '),
          h('code', null, '<state>/web.token'),
          L('），或在宿主机运行 ', '), or run '),
          h('code', null, 'starfane web'),
          L(' 自动登录。', ' to open pre-authenticated.')),
        rawTokenInp,
        h('div', { class: 'row', style: 'justify-content:flex-end' },
          btn(L('保存令牌并连接', 'Save Token & Connect'), { cls: 'sm', onclick: saveRawToken }))))));
}
