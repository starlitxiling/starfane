// starfane web console — built-in Git Diff viewer & inline code-review annotations
import { btn, copyText, emptyState, errText, errorBanner, h, skeleton, span, toast } from './dom.js';
import { loadSessionGitDiffApi, sendInputApi } from './api.js';
import { autoGrow } from './composer.js';
import { L } from './i18n.js';
import { APP, S, UI, draft, hostDisplayName, hostOf, isRemoteHost, sessionLabel } from './store.js';

const SVG_NS = 'http://www.w3.org/2000/svg';

// Per-session staged review comments: Map<sessionId, Map<commentKey, ReviewComment>>
// ReviewComment: { key, file, line, side: 'new'|'old', kind, snippet, comment, createdMs }
const sessionComments = new Map();

let dialogEl = null;
let keyListenerBound = false;

const modalState = {
  open: false,
  sessionId: '',
  loading: false,
  sending: false,
  err: null,
  data: null,
  context: 3,
  selectedFile: '',
  editingKey: null,
  draftText: '',
  wrapLines: false,
};

export function gitDiffIconSvg(size = 14) {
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
  const p1 = document.createElementNS(SVG_NS, 'circle');
  p1.setAttribute('cx', '4.5');
  p1.setAttribute('cy', '3.5');
  p1.setAttribute('r', '1.75');
  const p2 = document.createElementNS(SVG_NS, 'circle');
  p2.setAttribute('cx', '4.5');
  p2.setAttribute('cy', '12.5');
  p2.setAttribute('r', '1.75');
  const p3 = document.createElementNS(SVG_NS, 'circle');
  p3.setAttribute('cx', '11.5');
  p3.setAttribute('cy', '12.5');
  p3.setAttribute('r', '1.75');
  const l1 = document.createElementNS(SVG_NS, 'path');
  l1.setAttribute('d', 'M4.5 5.25v5.5M11.5 10.75V6.5a2 2 0 0 0-2-2H7.5');
  const l2 = document.createElementNS(SVG_NS, 'path');
  l2.setAttribute('d', 'M9 2.75 7.25 4.5 9 6.25');
  svg.append(p1, p2, p3, l1, l2);
  return svg;
}

function getCommentsMap(sid) {
  if (!sid) return new Map();
  let m = sessionComments.get(sid);
  if (!m) {
    m = new Map();
    sessionComments.set(sid, m);
  }
  return m;
}

export function getGitDiffCommentCount(sid) {
  return sessionComments.get(sid)?.size || 0;
}

function makeCommentKey(file, side, line) {
  return `${file}::${side}::${line}`;
}

function statusBadgeMeta(status) {
  switch (status) {
    case 'added':
      return { code: 'A', label: L('新增', 'Added'), cls: 'is-add' };
    case 'deleted':
      return { code: 'D', label: L('删除', 'Deleted'), cls: 'is-del' };
    case 'renamed':
      return { code: 'R', label: L('重命名', 'Renamed'), cls: 'is-ren' };
    case 'copied':
      return { code: 'C', label: L('复制', 'Copied'), cls: 'is-ren' };
    case 'untracked':
      return { code: 'U', label: L('未跟踪', 'Untracked'), cls: 'is-untracked' };
    default:
      return { code: 'M', label: L('修改', 'Modified'), cls: 'is-mod' };
  }
}

export function formatReviewPromptMarkdown(commentsList, branch) {
  const sorted = [...commentsList].sort((a, b) => {
    if (a.file !== b.file) return a.file.localeCompare(b.file);
    return (a.line || 0) - (b.line || 0);
  });
  const header = L(
    `请根据以下 Git Diff 行内审查批注（共 ${sorted.length} 处${branch ? `，分支 \`${branch}\`` : ''}）逐项检查并修改代码：`,
    `Please address the following ${sorted.length} inline Git Diff review comment(s)${branch ? ` on branch \`${branch}\`` : ''}:`,
  );
  const blocks = sorted.map((item, idx) => {
    const loc = item.side === 'old'
      ? `${item.file}:L${item.line} (${L('原文件删除行', 'deleted line')})`
      : `${item.file}:${item.line}`;
    const prefix = item.kind === 'add' ? '+' : (item.kind === 'del' ? '-' : ' ');
    const codeLine = `${prefix}${item.snippet || ''}`;
    return [
      `${idx + 1}. \`${loc}\``,
      '```diff',
      codeLine,
      '```',
      `${L('批注', 'Comment')}：${item.comment}`,
    ].join('\n');
  });
  return `${header}\n\n${blocks.join('\n\n')}`;
}

function insertReviewIntoComposer(sid, markdownText) {
  if (!sid || !markdownText) return false;
  const dk = `ws:msg:${sid}`;
  const comp = UI.wsShell?.comp;
  if (UI.composerMode !== 'direct') {
    UI.composerMode = 'direct';
    if (comp) {
      comp.directRow?.classList.remove('ws-hidden');
      comp.pipeSlot?.classList.add('ws-hidden');
    }
    APP.rerender();
  }
  const ta = UI.wsShell?.comp?.sid === sid ? UI.wsShell.comp.ta : null;
  const cur = ta ? ta.value : draft(dk);
  const sep = cur && !cur.endsWith('\n\n') ? (cur.endsWith('\n') ? '\n' : '\n\n') : '';
  const next = `${cur || ''}${sep}${markdownText}\n`;
  UI.drafts.set(dk, next);
  if (ta) {
    ta.value = next;
    ta.style.height = 'auto';
    autoGrow(ta);
    ta.focus({ preventScroll: true });
    ta.setSelectionRange(next.length, next.length);
  } else {
    APP.rerender();
  }
  return true;
}

function ensureDialogMounted() {
  if (dialogEl && dialogEl.isConnected) return dialogEl;
  dialogEl = h('dialog', {
    class: 'modal gdiff-dialog',
    'aria-label': L('Git Diff 代码审查', 'Git Diff Code Review'),
  });
  dialogEl.addEventListener('click', (e) => {
    if (e.target === dialogEl) closeGitDiffModal();
  });
  dialogEl.addEventListener('cancel', (e) => {
    if (modalState.editingKey) {
      e.preventDefault();
      modalState.editingKey = null;
      modalState.draftText = '';
      renderGitDiffDialog();
      return;
    }
    modalState.open = false;
  });
  document.body.appendChild(dialogEl);

  if (!keyListenerBound) {
    keyListenerBound = true;
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && modalState.open && dialogEl && !dialogEl.open) {
        closeGitDiffModal();
      }
    });
  }
  return dialogEl;
}

export function closeGitDiffModal() {
  modalState.open = false;
  modalState.editingKey = null;
  modalState.draftText = '';
  if (dialogEl) {
    if (typeof dialogEl.close === 'function' && dialogEl.open) {
      try {
        dialogEl.close();
      } catch (err) {
        console.debug('gdiff dialog close fallback:', err);
      }
    }
    dialogEl.removeAttribute('open');
    dialogEl.replaceChildren();
  }
  syncHeaderDiffBadge();
}

function syncHeaderDiffBadge() {
  const sid = modalState.sessionId;
  if (!sid) return;
  const btnEl = document.querySelector(`.ws-git-diff-btn[data-sid="${CSS.escape(sid)}"]`);
  if (!btnEl) return;
  const cnt = getGitDiffCommentCount(sid);
  const badge = btnEl.querySelector('.ws-diff-cnt');
  if (badge) {
    if (cnt > 0) {
      badge.textContent = String(cnt);
      badge.classList.remove('ws-hidden');
    } else {
      badge.textContent = '';
      badge.classList.add('ws-hidden');
    }
  }
}

async function fetchGitDiff(sid, { preserveSelection = true } = {}) {
  modalState.loading = true;
  modalState.err = null;
  renderGitDiffDialog();
  try {
    const res = await loadSessionGitDiffApi(sid, { context: modalState.context });
    if (!modalState.open || modalState.sessionId !== sid) return;
    modalState.data = res;
    modalState.loading = false;
    const files = Array.isArray(res?.files) ? res.files : [];
    if (!preserveSelection || !files.some((f) => f.path === modalState.selectedFile)) {
      modalState.selectedFile = '';
    }
    renderGitDiffDialog();
  } catch (e) {
    if (!modalState.open || modalState.sessionId !== sid) return;
    modalState.loading = false;
    modalState.err = errText(e);
    renderGitDiffDialog();
  }
}

export function openGitDiffModal(sessionId) {
  const sid = String(sessionId || '').trim();
  if (!sid) return;
  const dlg = ensureDialogMounted();
  const sameSession = modalState.sessionId === sid;
  modalState.open = true;
  modalState.sessionId = sid;
  modalState.editingKey = null;
  modalState.draftText = '';
  if (!sameSession) {
    modalState.data = null;
    modalState.selectedFile = '';
  }
  renderGitDiffDialog();
  if (!dlg.open) {
    if (typeof dlg.showModal === 'function') {
      try {
        dlg.showModal();
      } catch (err) {
        console.debug('git diff showModal fallback:', err);
        dlg.setAttribute('open', '');
      }
    } else {
      dlg.setAttribute('open', '');
    }
  }
  fetchGitDiff(sid, { preserveSelection: sameSession });
}

function startEditingComment(fileObj, lineObj) {
  const side = lineObj.kind === 'del' ? 'old' : 'new';
  const line = side === 'old' ? lineObj.old_lineno : lineObj.new_lineno;
  if (!line) return;
  const key = makeCommentKey(fileObj.path, side, line);
  const existing = getCommentsMap(modalState.sessionId).get(key);
  modalState.editingKey = key;
  modalState.draftText = existing ? existing.comment : '';
  renderGitDiffDialog();
  requestAnimationFrame(() => {
    const ta = dialogEl?.querySelector('.gdiff-cmt-ta');
    if (ta) {
      ta.focus();
      ta.setSelectionRange(ta.value.length, ta.value.length);
    }
  });
}

function saveInlineComment(fileObj, lineObj) {
  const sid = modalState.sessionId;
  const text = (modalState.draftText || '').trim();
  if (!text) {
    toast(L('请输入批注内容', 'Please enter a review comment'), 'warn');
    return;
  }
  const side = lineObj.kind === 'del' ? 'old' : 'new';
  const line = side === 'old' ? lineObj.old_lineno : lineObj.new_lineno;
  const key = makeCommentKey(fileObj.path, side, line);
  const map = getCommentsMap(sid);
  map.set(key, {
    key,
    file: fileObj.path,
    line,
    side,
    kind: lineObj.kind,
    snippet: lineObj.content || '',
    comment: text,
    createdMs: Date.now(),
  });
  modalState.editingKey = null;
  modalState.draftText = '';
  syncHeaderDiffBadge();
  renderGitDiffDialog();
}

function removeInlineComment(key) {
  const map = getCommentsMap(modalState.sessionId);
  map.delete(key);
  if (modalState.editingKey === key) {
    modalState.editingKey = null;
    modalState.draftText = '';
  }
  syncHeaderDiffBadge();
  renderGitDiffDialog();
}

async function handleSendAllComments() {
  const sid = modalState.sessionId;
  const map = getCommentsMap(sid);
  if (!sid || map.size === 0 || modalState.sending) return;
  const branch = modalState.data?.branch || '';
  const promptText = formatReviewPromptMarkdown([...map.values()], branch);

  modalState.sending = true;
  renderGitDiffDialog();
  try {
    const res = await sendInputApi(sid, promptText);
    const delivered = Boolean(res && (res.status === 'delivered' || res.status === 'sent'));
    if (delivered) {
      const sentCount = map.size;
      map.clear();
      modalState.sending = false;
      closeGitDiffModal();
      toast(
        L(`已发送 ${sentCount} 条 Git Diff 批注给当前会话`, `Sent ${sentCount} Git Diff comment(s) to session`),
        'ok',
      );
      return;
    }
    modalState.sending = false;
    renderGitDiffDialog();
    toast(
      L('当前会话未能立即接收输入，批注已保留，可点击「填入输入框」稍后发送', 'Session did not accept input immediately — comments preserved; use "Insert into Composer" if needed'),
      'warn',
    );
  } catch (e) {
    modalState.sending = false;
    renderGitDiffDialog();
    toast(L(`发送批注失败：${errText(e)}`, `Failed to send review: ${errText(e)}`), 'err');
  }
}

function handleInsertIntoComposer() {
  const sid = modalState.sessionId;
  const map = getCommentsMap(sid);
  if (!sid || map.size === 0) return;
  const count = map.size;
  const branch = modalState.data?.branch || '';
  const promptText = formatReviewPromptMarkdown([...map.values()], branch);
  if (insertReviewIntoComposer(sid, promptText)) {
    map.clear();
    closeGitDiffModal();
    toast(
      L(`已将 ${count} 条批注填入会话输入框`, `Inserted ${count} review comment(s) into composer`),
      'ok',
    );
  }
}

function renderInlineCommentEditor(fileObj, lineObj, existing) {
  const side = lineObj.kind === 'del' ? 'old' : 'new';
  const line = side === 'old' ? lineObj.old_lineno : lineObj.new_lineno;
  const locLabel = side === 'old' ? `${fileObj.path}:L${line} (${L('删除行', 'del')})` : `${fileObj.path}:${line}`;
  const ta = h('textarea', {
    class: 'inp gdiff-cmt-ta',
    rows: '3',
    placeholder: L('输入针对该行的修改意见或问题（Cmd/Ctrl+Enter 保存，Esc 取消）…', 'Write review feedback for this line (Cmd/Ctrl+Enter to save, Esc to cancel)…'),
    value: modalState.draftText,
    oninput: (e) => { modalState.draftText = e.target.value; },
    onkeydown: (e) => {
      if (e.isComposing) return;
      if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
        e.preventDefault();
        saveInlineComment(fileObj, lineObj);
      } else if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        modalState.editingKey = null;
        modalState.draftText = '';
        renderGitDiffDialog();
      }
    },
  });
  return h('div', { class: 'gdiff-cmt-editor' },
    h('div', { class: 'gdiff-cmt-editor-head' },
      h('code', { class: 'gdiff-cmt-loc' }, locLabel),
      span('muted', L('Cmd/Ctrl + Enter 保存', 'Cmd/Ctrl + Enter to save'))),
    ta,
    h('div', { class: 'gdiff-cmt-editor-acts' },
      existing ? btn(L('删除批注', 'Remove'), {
        cls: 'ghost xs danger',
        onclick: () => removeInlineComment(existing.key),
      }) : null,
      btn(L('取消', 'Cancel'), {
        cls: 'ghost xs',
        onclick: () => {
          modalState.editingKey = null;
          modalState.draftText = '';
          renderGitDiffDialog();
        },
      }),
      btn(existing ? L('更新批注', 'Update') : L('添加批注', 'Add comment'), {
        cls: 'primary xs',
        onclick: () => saveInlineComment(fileObj, lineObj),
      })),
  );
}

function renderSavedCommentCard(cmt, fileObj, lineObj) {
  const locLabel = cmt.side === 'old'
    ? `${cmt.file}:L${cmt.line} (${L('删除行', 'deleted')})`
    : `${cmt.file}:${cmt.line}`;
  return h('div', { class: 'gdiff-cmt-card' },
    h('div', { class: 'gdiff-cmt-card-head' },
      h('div', { class: 'row-nowrap', style: 'gap:6px;min-width:0' },
        span('tag gdiff-cmt-pill', L('行内批注', 'Review')),
        h('code', { class: 'gdiff-cmt-loc trunc' }, locLabel)),
      h('div', { class: 'row-nowrap', style: 'gap:4px;flex-shrink:0' },
        btn(L('编辑', 'Edit'), {
          cls: 'ghost xs',
          onclick: () => startEditingComment(fileObj, lineObj),
        }),
        btn(L('删除', 'Delete'), {
          cls: 'ghost xs danger',
          onclick: () => removeInlineComment(cmt.key),
        }))),
    h('div', { class: 'gdiff-cmt-body' }, cmt.comment),
  );
}

function renderDiffFileCard(fileObj, commentsMap) {
  const meta = statusBadgeMeta(fileObj.status);
  const fileCommentCount = [...commentsMap.values()].filter((c) => c.file === fileObj.path).length;
  const copyPathBtn = h('button', {
    type: 'button',
    class: 'btn ghost xs gdiff-copy-path',
    title: L('复制相对路径', 'Copy relative path'),
    onclick: (e) => copyText(fileObj.path, e.currentTarget),
  }, L('复制路径', 'Copy path'));

  const header = h('div', { class: 'gdiff-file-head' },
    h('div', { class: 'gdiff-file-title-row' },
      span(`gdiff-status-badge ${meta.cls}`, meta.code),
      h('span', { class: 'gdiff-file-path mono', title: fileObj.path },
        fileObj.old_path ? `${fileObj.old_path} → ${fileObj.path}` : fileObj.path),
      fileCommentCount > 0
        ? span('tag gdiff-file-cmt-cnt', L(`${fileCommentCount} 批注`, `${fileCommentCount} note${fileCommentCount > 1 ? 's' : ''}`))
        : null),
    h('div', { class: 'gdiff-file-stats' },
      fileObj.insertions > 0 ? span('gdiff-stat-add tabular', `+${fileObj.insertions}`) : null,
      fileObj.deletions > 0 ? span('gdiff-stat-del tabular', `-${fileObj.deletions}`) : null,
      copyPathBtn),
  );

  let body;
  if (fileObj.binary) {
    body = h('div', { class: 'gdiff-file-note muted' },
      L('二进制文件改动（不支持行内文本对比）', 'Binary file changed (text diff unavailable)'));
  } else if (!Array.isArray(fileObj.hunks) || fileObj.hunks.length === 0) {
    body = h('div', { class: 'gdiff-file-note muted' },
      fileObj.truncated
        ? L('未跟踪文件超出总预览体积上限，已省略正文', 'Untracked file omitted due to preview size cap')
        : L('仅文件状态/重命名变更（无正文行差异）', 'Metadata or rename change only (no line changes)'));
  } else {
    const rows = [];
    for (const hunk of fileObj.hunks) {
      rows.push(h('div', { class: 'gdiff-hunk-hdr mono' }, hunk.header));
      for (const ln of (hunk.lines || [])) {
        const side = ln.kind === 'del' ? 'old' : 'new';
        const lineNo = side === 'old' ? ln.old_lineno : ln.new_lineno;
        const cKey = lineNo ? makeCommentKey(fileObj.path, side, lineNo) : '';
        const existingCmt = cKey ? commentsMap.get(cKey) : null;
        const isEditing = Boolean(cKey && modalState.editingKey === cKey);
        const prefix = ln.kind === 'add' ? '+' : (ln.kind === 'del' ? '-' : ' ');

        const addBtn = lineNo ? h('button', {
          type: 'button',
          class: `gdiff-line-cmt-btn${existingCmt ? ' has-cmt' : ''}`,
          title: existingCmt ? L('编辑此行批注', 'Edit comment on this line') : L('在此行添加批注', 'Add review comment on this line'),
          'aria-label': L(`批注 ${fileObj.path}:${lineNo}`, `Comment on ${fileObj.path}:${lineNo}`),
          onclick: () => startEditingComment(fileObj, ln),
        }, existingCmt ? L('✎ 已批注', '✎ Note') : L('+ 批注', '+ Note')) : null;

        rows.push(
          h('div', {
            class: `gdiff-line is-${ln.kind}${existingCmt ? ' has-cmt' : ''}${modalState.wrapLines ? ' is-wrap' : ''}`,
          },
          h('span', {
            class: 'gdiff-ln gdiff-ln-old tabular',
            onclick: lineNo ? () => startEditingComment(fileObj, ln) : null,
          }, ln.old_lineno != null ? String(ln.old_lineno) : ''),
          h('span', {
            class: 'gdiff-ln gdiff-ln-new tabular',
            onclick: lineNo ? () => startEditingComment(fileObj, ln) : null,
          }, ln.new_lineno != null ? String(ln.new_lineno) : ''),
          h('span', { class: 'gdiff-prefix' }, prefix),
          h('span', { class: 'gdiff-code' }, ln.content || ' '),
          addBtn),
        );

        if (isEditing) {
          rows.push(renderInlineCommentEditor(fileObj, ln, existingCmt));
        } else if (existingCmt) {
          rows.push(renderSavedCommentCard(existingCmt, fileObj, ln));
        }
      }
    }
    if (fileObj.truncated) {
      rows.push(h('div', { class: 'gdiff-file-note warn' },
        L('该文件差异较长，已截断显示前部内容', 'File diff truncated to keep viewer responsive')));
    }
    body = h('div', { class: 'gdiff-hunks' }, rows);
  }

  return h('section', {
    class: 'gdiff-file-card',
    'data-file-path': fileObj.path,
  }, header, body);
}

function renderGitDiffDialog() {
  if (!dialogEl || !modalState.open) return;
  const sid = modalState.sessionId;
  const s = S.sessions.get(sid);
  const hid = s ? hostOf(s) : 'local';
  const hostLbl = isRemoteHost(hid) ? hostDisplayName(hid) : L('本机', 'Local');
  const sessTitle = s ? sessionLabel(s) : sid;
  const d = modalState.data;
  const commentsMap = getCommentsMap(sid);
  const commentCount = commentsMap.size;

  const ctxSelect = h('select', {
    class: 'inp sm gdiff-ctx-sel',
    'aria-label': L('上下文行数', 'Context lines'),
    onchange: (e) => {
      modalState.context = Number(e.target.value) || 3;
      fetchGitDiff(sid, { preserveSelection: true });
    },
  },
  [3, 8, 15].map((n) => h('option', { value: String(n), selected: modalState.context === n }, L(`上下文 ${n} 行`, `${n} ctx lines`))));

  const wrapBtn = btn(modalState.wrapLines ? L('自动换行：开', 'Wrap: On') : L('自动换行', 'Wrap'), {
    cls: modalState.wrapLines ? 'primary sm' : 'sm',
    onclick: () => {
      modalState.wrapLines = !modalState.wrapLines;
      renderGitDiffDialog();
    },
  });

  const refreshBtn = btn(L('刷新', 'Refresh'), {
    cls: 'sm',
    disabled: modalState.loading,
    onclick: () => fetchGitDiff(sid, { preserveSelection: true }),
  });

  const closeBtn = h('button', {
    type: 'button',
    class: 'gdiff-close-btn',
    'aria-label': L('关闭 Git Diff', 'Close Git Diff'),
    onclick: () => closeGitDiffModal(),
  }, '×');

  const topBar = h('div', { class: 'gdiff-head' },
    h('div', { class: 'gdiff-head-left' },
      h('div', { class: 'gdiff-title-row' },
        gitDiffIconSvg(16),
        h('h3', { class: 'gdiff-title' }, L('Git Diff 与行内批注', 'Git Diff & Inline Review')),
        span('tag mono', hostLbl),
        span('muted trunc gdiff-sess-lbl', sessTitle)),
      d?.is_git_repo ? h('div', { class: 'gdiff-sub-row' },
        d.branch ? span('tag gdiff-branch-pill mono', `⎇ ${d.branch}`) : null,
        d.repo_root ? h('code', { class: 'gdiff-root-path trunc', title: d.repo_root }, d.repo_root) : null,
        span('gdiff-summary-pills',
          span('tag tabular', L(`${d.summary?.files_changed || 0} 个文件`, `${d.summary?.files_changed || 0} files`)),
          (d.summary?.insertions || 0) > 0 ? span('gdiff-stat-add tabular', `+${d.summary.insertions}`) : null,
          (d.summary?.deletions || 0) > 0 ? span('gdiff-stat-del tabular', `-${d.summary.deletions}`) : null,
          d.truncated ? span('tag warn', L('部分截断', 'Truncated')) : null)) : null),
    h('div', { class: 'gdiff-head-right' },
      ctxSelect,
      wrapBtn,
      refreshBtn,
      closeBtn),
  );

  let mainBody;
  if (modalState.loading && !d) {
    mainBody = h('div', { class: 'gdiff-state-box' }, skeleton(6));
  } else if (modalState.err) {
    mainBody = h('div', { class: 'gdiff-state-box' },
      errorBanner(modalState.err, L('重试加载', 'Retry'), () => fetchGitDiff(sid)));
  } else if (!d || !d.is_git_repo) {
    mainBody = h('div', { class: 'gdiff-state-box' },
      emptyState(
        L('当前会话目录不是 Git 仓库', 'Not a Git Repository'),
        L('该会话的工作目录未检测到 .git 仓库，无法展示变更对比。', 'No Git worktree was detected in this session’s working directory.'),
      ));
  } else if (!Array.isArray(d.files) || d.files.length === 0) {
    mainBody = h('div', { class: 'gdiff-state-box' },
      emptyState(
        L('工作区干净，暂无未提交改动', 'Working Tree Clean'),
        L(
          `分支 ${d.branch || 'HEAD'} 当前没有已修改、已暂存或新增未跟踪文件。`,
          `Branch ${d.branch || 'HEAD'} has no modified, staged, or untracked files.`,
        ),
      ));
  } else {
    const files = d.files;
    const visibleFiles = modalState.selectedFile
      ? files.filter((f) => f.path === modalState.selectedFile)
      : files;

    const allBtn = h('button', {
      type: 'button',
      class: `gdiff-file-nav-item${!modalState.selectedFile ? ' is-active' : ''}`,
      onclick: () => {
        modalState.selectedFile = '';
        renderGitDiffDialog();
      },
    },
    span('gdiff-file-nav-name', L(`全部变更文件 (${files.length})`, `All changed files (${files.length})`)));

    const fileItems = files.map((f) => {
      const meta = statusBadgeMeta(f.status);
      const fCmts = [...commentsMap.values()].filter((c) => c.file === f.path).length;
      const isAct = modalState.selectedFile === f.path;
      return h('button', {
        type: 'button',
        class: `gdiff-file-nav-item${isAct ? ' is-active' : ''}`,
        title: f.path,
        onclick: () => {
          modalState.selectedFile = isAct ? '' : f.path;
          renderGitDiffDialog();
        },
      },
      span(`gdiff-status-badge ${meta.cls}`, meta.code),
      span('gdiff-file-nav-name mono trunc', f.path),
      fCmts > 0 ? span('gdiff-nav-cmt-dot tabular', String(fCmts)) : null,
      span('gdiff-file-nav-nums tabular',
        f.insertions > 0 ? span('gdiff-stat-add', `+${f.insertions}`) : null,
        f.deletions > 0 ? span('gdiff-stat-del', `-${f.deletions}`) : null));
    });

    const sidebar = h('aside', { class: 'gdiff-sidebar', 'aria-label': L('变更文件列表', 'Changed files') },
      allBtn,
      fileItems);

    const diffStream = h('div', { class: 'gdiff-stream' },
      visibleFiles.map((f) => renderDiffFileCard(f, commentsMap)));

    mainBody = h('div', { class: 'gdiff-split' }, sidebar, diffStream);
  }

  const footer = h('div', { class: `gdiff-foot${commentCount > 0 ? ' has-cmts' : ''}` },
    h('div', { class: 'gdiff-foot-info' },
      commentCount > 0
        ? [
          span('tag gdiff-foot-badge tabular', L(`已选 ${commentCount} 条批注`, `${commentCount} comment${commentCount > 1 ? 's' : ''} staged`)),
          btn(L('清空批注', 'Clear all'), {
            cls: 'ghost xs danger',
            disabled: modalState.sending,
            onclick: () => {
              commentsMap.clear();
              modalState.editingKey = null;
              modalState.draftText = '';
              syncHeaderDiffBadge();
              renderGitDiffDialog();
            },
          }),
        ]
        : (d?.is_git_repo && Array.isArray(d.files) && d.files.length > 0
          ? span('muted gdiff-foot-hint', L('点击任意代码行右侧「+ 批注」或行号可添加多文件行级审查意见并一键回传给 Agent', 'Click "+ Note" or a line number to attach inline review comments and send them back to the session'))
          : span('muted gdiff-foot-hint', L('当前无未提交代码差异可供批注', 'No uncommitted diff lines to annotate')))),
    h('div', { class: 'gdiff-foot-acts' },
      commentCount > 0 ? btn(L('填入输入框', 'Insert into Composer'), {
        cls: 'sm',
        disabled: modalState.sending,
        onclick: () => handleInsertIntoComposer(),
      }) : null,
      commentCount > 0 ? btn(
        modalState.sending
          ? L('发送中…', 'Sending…')
          : L('一键发送批注给当前会话', 'Send Review to Session'),
        {
          cls: 'primary sm',
          disabled: modalState.sending,
          onclick: () => handleSendAllComments(),
        },
      ) : btn(L('关闭', 'Close'), {
        cls: 'sm',
        onclick: () => closeGitDiffModal(),
      })),
  );

  dialogEl.replaceChildren(
    h('div', { class: 'gdiff-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      topBar,
      mainBody,
      footer),
  );
}

export function buildGitDiffHeaderButton(s) {
  const sid = s.session_id;
  const cnt = getGitDiffCommentCount(sid);
  return h('button', {
    type: 'button',
    class: 'btn sm ws-git-diff-btn',
    'data-action': 'git-diff',
    'data-sid': sid,
    'aria-label': L('查看 Git Diff 与行内批注', 'Open Git Diff & inline review'),
    title: L('查看当前会话工作区 Git Diff 并添加行内审查批注', 'Inspect Git Diff and send inline review comments'),
    onclick: () => openGitDiffModal(sid),
  },
  gitDiffIconSvg(14),
  span('ws-lbl-desk', 'Git Diff'),
  span(`ws-diff-cnt tabular${cnt > 0 ? '' : ' ws-hidden'}`, cnt > 0 ? String(cnt) : ''));
}
