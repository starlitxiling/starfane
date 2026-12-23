// starfane web console — local & remote file:// link chooser & preview launcher
import { api } from './api.js';
import { btn, copyText, h, span, toast } from './dom.js';
import { L } from './i18n.js';
import { APP, currentSession, enc, hostDisplayName, windowZoomFactor } from './store.js';

let activePop = null;
let initialized = false;

function iconForOption(opt) {
  if (opt.id === 'default') return '✨';
  if (opt.id === 'reveal') return '📁';
  if (opt.category === 'editor') return '📝';
  if (opt.category === 'media') return '🎬';
  if (opt.category === 'doc') return '📖';
  if (opt.category === 'terminal') return '⌘';
  return '↗';
}

function shellQuoteArg(s) {
  const str = String(s || '');
  return `'${str.replace(/'/g, "'\\''")}'`;
}

function fileHashSuffix(opts) {
  const ls = Number(opts?.line_start);
  if (!Number.isFinite(ls) || ls <= 0) return '';
  const le = Number(opts?.line_end);
  if (Number.isFinite(le) && le > ls) return `#L${ls}-L${le}`;
  return `#L${ls}`;
}

export function closeFileLinkPopover() {
  if (!activePop) return;
  activePop.el.remove();
  activePop = null;
}

function positionPopover(popEl, anchorEl) {
  const z = windowZoomFactor();
  const vw = (window.innerWidth || 1280) / z;
  const vh = (window.innerHeight || 800) / z;
  const rect = anchorEl.getBoundingClientRect();
  const anchorLeft = rect.left / z;
  const anchorTop = rect.top / z;
  const anchorBottom = rect.bottom / z;
  const popW = Math.min(360, vw - 24);
  popEl.style.width = `${Math.round(popW)}px`;
  popEl.style.left = '0px';
  popEl.style.top = '0px';
  const popRect = popEl.getBoundingClientRect();
  const estH = Math.max((popRect.height || 0) / z || 240, 200);

  let left = anchorLeft;
  if (left + popW > vw - 12) left = vw - popW - 12;
  if (left < 12) left = 12;

  let top = anchorBottom + 8;
  if (top + estH > vh - 12) {
    const above = anchorTop - estH - 8;
    top = above >= 12 ? above : Math.max(12, vh - estH - 12);
  }
  popEl.style.left = `${Math.round(left)}px`;
  popEl.style.top = `${Math.round(top)}px`;
}

function renderPopoverBody(popEl, rawUrl, res, errMsg, session) {
  const sid = session?.session_id || '';
  const lineSuffix = fileHashSuffix(res);
  const pathDisplay = res?.path
    ? `${res.path}${lineSuffix}`
    : rawUrl.replace(/^file:\/\/(?:localhost)?/i, '');

  const closeBtn = h('button', {
    type: 'button',
    class: 'file-open-close',
    title: L('关闭', 'Close'),
    'aria-label': L('关闭', 'Close'),
    onclick: () => closeFileLinkPopover(),
  }, '✕');

  if (errMsg) {
    popEl.replaceChildren(
      h('div', { class: 'file-open-head' },
        h('strong', { class: 'file-open-title trunc' }, L('无法读取文件路径', 'Cannot resolve path')),
        closeBtn),
      h('div', { class: 'file-open-path' }, pathDisplay),
      h('div', { class: 'file-open-err' }, errMsg),
      h('div', { class: 'file-open-foot' },
        btn(L('📋 复制路径', '📋 Copy path'), {
          cls: 'xs',
          onclick: (e) => copyText(pathDisplay, e.currentTarget),
        })),
    );
    return;
  }

  if (!res) {
    popEl.replaceChildren(
      h('div', { class: 'file-open-head' },
        h('strong', { class: 'file-open-title trunc' }, L('正在检测打开方式…', 'Checking open options…')),
        closeBtn),
      h('div', { class: 'file-open-path' }, pathDisplay),
    );
    return;
  }

  if (res.is_remote) {
    const hid = res.host_id || 'remote';
    const hostLbl = res.host_display_name || hostDisplayName(hid, session);
    const scpTarget = res.ssh_target || hid;
    const scpCmd = `scp -r ${scpTarget}:${shellQuoteArg(res.path)} ./`;
    const headIcon = res.is_dir ? '📁' : (res.preview_kind === 'video' ? '🎬' : res.preview_kind === 'image' ? '🖼' : '📄');
    const lineTag = lineSuffix ? span('tag mono', lineSuffix.slice(1)) : null;

    const remoteActions = [];
    if (res.view_url) {
      remoteActions.push(h('a', {
        href: res.view_url,
        target: '_blank',
        rel: 'noopener noreferrer',
        class: 'btn primary sm file-open-opt',
        onclick: () => setTimeout(closeFileLinkPopover, 80),
      }, span(null, '🌐 '), span(null, res.is_dir ? L('新标签页浏览远端目录', 'Browse remote folder in new tab') : L('新标签页只读预览', 'Preview remote file in new tab'))));
    }
    if (res.vscode_remote_url) {
      remoteActions.push(h('a', {
        href: res.vscode_remote_url,
        class: 'btn sm file-open-opt',
        onclick: () => setTimeout(closeFileLinkPopover, 80),
      }, span(null, '📝 '), span(null, L('用 VS Code (Remote-SSH) 打开', 'Open in VS Code (Remote-SSH)'))));
    }
    if (res.cursor_remote_url) {
      remoteActions.push(h('a', {
        href: res.cursor_remote_url,
        class: 'btn sm file-open-opt',
        onclick: () => setTimeout(closeFileLinkPopover, 80),
      }, span(null, '📝 '), span(null, L('用 Cursor (Remote-SSH) 打开', 'Open in Cursor (Remote-SSH)'))));
    }

    if (res.synced_local_path && Array.isArray(res.synced_options) && res.synced_options.length) {
      remoteActions.push(h('div', { class: 'file-open-sec-lbl' },
        L(`🔄 打开本地同步副本 (${res.synced_local_path})`, `🔄 Open local synced mirror (${res.synced_local_path})`)));
      for (const opt of res.synced_options) {
        remoteActions.push(btn(
          `${iconForOption(opt)} ${opt.label}`,
          {
            cls: 'sm file-open-opt',
            onclick: async () => {
              try {
                await api('POST', '/api/files/open', {
                  path: `${res.synced_local_path}${lineSuffix}`,
                  app_id: opt.id,
                  session_id: sid || undefined,
                });
                toast(L(`已用 ${opt.label} 打开本地同步副本`, `Opened synced mirror with ${opt.label}`), 'ok');
                closeFileLinkPopover();
              } catch (err) {
                toast(L(`打开失败：${err?.message || err}`, `Open failed: ${err?.message || err}`), 'err');
              }
            },
          },
        ));
      }
    }

    remoteActions.push(
      btn(L('📋 复制远端路径', '📋 Copy remote path'), {
        cls: 'sm file-open-opt',
        onclick: (e) => {
          copyText(pathDisplay, e.currentTarget);
          closeFileLinkPopover();
        },
      }),
      btn(L('📋 复制 scp 下载命令', '📋 Copy scp command'), {
        cls: 'sm file-open-opt',
        onclick: (e) => {
          copyText(scpCmd, e.currentTarget);
          closeFileLinkPopover();
        },
      }),
    );

    popEl.replaceChildren(...[
      h('div', { class: 'file-open-head' },
        h('div', { class: 'row', style: 'min-width:0;gap:6px' },
          span('tag soft-amber', hostLbl),
          span(null, headIcon),
          h('strong', { class: 'file-open-title trunc' }, res.name || pathDisplay),
          lineTag),
        closeBtn),
      h('div', { class: 'file-open-path' }, pathDisplay),
      res.remote_note ? h('div', { class: 'file-open-hint' }, res.remote_note) : null,
      h('div', { class: 'file-open-list' }, remoteActions),
      h('div', { class: 'file-open-foot' },
        span('muted', `SSH · ${scpTarget}`),
        res.download_url ? h('a', {
          href: res.download_url,
          download: res.name || '',
          class: 'btn xs',
          onclick: () => setTimeout(closeFileLinkPopover, 80),
        }, L('⬇ 下载', '⬇ Download')) : null),
    ].filter(Boolean));
    return;
  }

  const headIcon = res.is_dir ? '📁' : (res.preview_kind === 'video' ? '🎬' : res.preview_kind === 'image' ? '🖼' : '📄');
  const lineTag = lineSuffix ? span('tag mono', lineSuffix.slice(1)) : null;

  const listChildren = [];
  if (res.view_url) {
    listChildren.push(h('a', {
      href: res.view_url,
      target: '_blank',
      rel: 'noopener noreferrer',
      class: 'btn primary sm file-open-opt',
      onclick: () => setTimeout(closeFileLinkPopover, 80),
    }, span(null, '🌐 '), span(null, res.is_dir ? L('新标签页浏览目录', 'Browse folder in new tab') : L('新标签页预览', 'Preview in new tab'))));
  }

  for (const opt of res.options || []) {
    listChildren.push(btn(
      `${iconForOption(opt)} ${opt.label}`,
      {
        cls: 'sm file-open-opt',
        onclick: async () => {
          try {
            await api('POST', '/api/files/open', {
              path: `${res.path}${lineSuffix}`,
              app_id: opt.id,
              session_id: sid || undefined,
            });
            toast(L(`已用 ${opt.label} 打开`, `Opened with ${opt.label}`), 'ok');
            closeFileLinkPopover();
          } catch (err) {
            toast(L(`打开失败：${err?.message || err}`, `Open failed: ${err?.message || err}`), 'err');
          }
        },
      },
    ));
  }

  popEl.replaceChildren(
    h('div', { class: 'file-open-head' },
      h('div', { class: 'row', style: 'min-width:0;gap:6px' },
        span(null, headIcon),
        h('strong', { class: 'file-open-title trunc' }, res.name || pathDisplay),
        lineTag),
      closeBtn),
    h('div', { class: 'file-open-path' }, pathDisplay),
    h('div', { class: 'file-open-list' }, listChildren),
    h('div', { class: 'file-open-foot' },
      btn(L('📋 复制路径', '📋 Copy path'), {
        cls: 'xs',
        onclick: (e) => {
          copyText(pathDisplay, e.currentTarget);
          closeFileLinkPopover();
        },
      }),
      res.download_url ? h('a', {
        href: res.download_url,
        download: res.name || '',
        class: 'btn xs',
        onclick: () => setTimeout(closeFileLinkPopover, 80),
      }, L('⬇ 下载', '⬇ Download')) : null),
  );
}

async function openFileChooserPopover(anchorEl, rawUrl) {
  if (activePop && activePop.anchor === anchorEl) {
    closeFileLinkPopover();
    return;
  }
  closeFileLinkPopover();

  const session = currentSession();
  const sid = session?.session_id || '';
  const popEl = h('div', {
    class: 'file-open-pop',
    role: 'dialog',
    'aria-label': L('选择打开方式', 'Open file with'),
  });
  renderPopoverBody(popEl, rawUrl, null, null, session);
  document.body.appendChild(popEl);
  positionPopover(popEl, anchorEl);
  activePop = { el: popEl, anchor: anchorEl };

  try {
    const q = `/api/files/options?path=${enc(rawUrl)}${sid ? `&session_id=${enc(sid)}` : ''}`;
    const res = await api('GET', q);
    if (!activePop || activePop.el !== popEl) return;
    renderPopoverBody(popEl, rawUrl, res, null, session);
    positionPopover(popEl, anchorEl);
  } catch (err) {
    if (!activePop || activePop.el !== popEl) return;
    renderPopoverBody(popEl, rawUrl, null, err?.message || String(err), session);
    positionPopover(popEl, anchorEl);
  }
}

export function initFileLinkHandler() {
  if (initialized) return;
  initialized = true;

  document.addEventListener('click', (e) => {
    const target = e.target;
    if (!(target instanceof Element)) return;

    const link = target.closest('a.md-file-link');
    if (link) {
      const rawUrl = link.getAttribute('data-file-url') || link.getAttribute('href') || '';
      if (/^file:\/\//i.test(rawUrl)) {
        e.preventDefault();
        openFileChooserPopover(link, rawUrl);
        return;
      }
    }

    if (activePop && !activePop.el.contains(target)) {
      closeFileLinkPopover();
    }
  });

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && activePop) {
      closeFileLinkPopover();
    }
  });

  APP.closeFileLinkPopover = closeFileLinkPopover;
}
