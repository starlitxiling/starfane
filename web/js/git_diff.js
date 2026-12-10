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
let dialogView = null;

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
      const prevKey = modalState.editingKey;
      modalState.editingKey = null;
      modalState.draftText = '';
      patchGitDiffCommentUI([prevKey]);
      return;
    }
    if (dialogView?.scrollRaf) {
      cancelAnimationFrame(dialogView.scrollRaf);
      dialogView.scrollRaf = 0;
    }
    modalState.open = false;
    dialogView = null;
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
  if (dialogView?.scrollRaf) {
    cancelAnimationFrame(dialogView.scrollRaf);
    dialogView.scrollRaf = 0;
  }
  dialogView = null;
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

function buildGitDiffFooter(sid, d, commentsMap) {
  const commentCount = commentsMap.size;
  return h('div', { class: `gdiff-foot${commentCount > 0 ? ' has-cmts' : ''}` },
    h('div', { class: 'gdiff-foot-info' },
      commentCount > 0
        ? [
          span('tag gdiff-foot-badge tabular', L(`已选 ${commentCount} 条批注`, `${commentCount} comment${commentCount > 1 ? 's' : ''} staged`)),
          btn(L('清空批注', 'Clear all'), {
            cls: 'ghost xs danger',
            disabled: modalState.sending,
            onclick: () => {
              const keys = [...commentsMap.keys()];
              if (modalState.editingKey) keys.push(modalState.editingKey);
              commentsMap.clear();
              modalState.editingKey = null;
              modalState.draftText = '';
              patchGitDiffCommentUI(keys);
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
}

const DIFF_WINDOW_THRESHOLD_LINES = 400;
const DIFF_CHUNK_ROWS = 48;
const DIFF_HUNK_HDR_HEIGHT = 28;
const DIFF_MOUNT_OVERSCAN_PX = 1600;
const DIFF_UNMOUNT_OVERSCAN_PX = 2600;

function chunkHasPinnedComments(chunk, commentsMap) {
  for (let i = 0; i < chunk.items.length; i++) {
    const cKey = chunk.items[i].cKey;
    if (cKey && (commentsMap.has(cKey) || modalState.editingKey === cKey)) return true;
  }
  return false;
}

function createDiffSlotElement(cKey, fileObj, lineObj, existingCmt, isEditing) {
  const slotEl = document.createElement('div');
  slotEl.className = 'gdiff-cmt-slot';
  slotEl.dataset.cmtKey = cKey;
  if (isEditing) {
    slotEl.appendChild(renderInlineCommentEditor(fileObj, lineObj, existingCmt));
  } else if (existingCmt) {
    slotEl.appendChild(renderSavedCommentCard(existingCmt, fileObj, lineObj));
  }
  return slotEl;
}

function mountDiffChunk(chunk, commentsMap, viewRefs) {
  if (chunk.mounted) return;
  const frag = document.createDocumentFragment();
  const items = chunk.items;
  const noteText = L('✎ 已批注', '✎ Note');
  const addText = L('+ 批注', '+ Note');
  const noteTitle = L('编辑此行批注', 'Edit comment on this line');
  const addTitle = L('在此行添加批注', 'Add review comment on this line');

  for (let i = 0; i < items.length; i++) {
    const it = items[i];
    if (it.t === 'h') {
      const hdrEl = document.createElement('div');
      hdrEl.className = 'gdiff-hunk-hdr mono';
      hdrEl.textContent = it.header;
      frag.appendChild(hdrEl);
      continue;
    }

    const ln = it.lineObj;
    const cKey = it.cKey;
    const existingCmt = cKey ? commentsMap.get(cKey) : null;
    const isEditing = Boolean(cKey && modalState.editingKey === cKey);

    const lineEl = document.createElement('div');
    lineEl.className = `gdiff-line is-${ln.kind}${existingCmt ? ' has-cmt' : ''}`;
    if (cKey) lineEl.dataset.cmtKey = cKey;

    const oldSpan = document.createElement('span');
    oldSpan.className = 'gdiff-ln gdiff-ln-old tabular';
    if (it.oldText) oldSpan.textContent = it.oldText;

    const newSpan = document.createElement('span');
    newSpan.className = 'gdiff-ln gdiff-ln-new tabular';
    if (it.newText) newSpan.textContent = it.newText;

    const pfxSpan = document.createElement('span');
    pfxSpan.className = 'gdiff-prefix';
    pfxSpan.textContent = it.prefix;

    const codeSpan = document.createElement('span');
    codeSpan.className = 'gdiff-code';
    codeSpan.textContent = it.contentText;

    lineEl.append(oldSpan, newSpan, pfxSpan, codeSpan);

    let addBtn = null;
    if (cKey) {
      addBtn = document.createElement('button');
      addBtn.type = 'button';
      addBtn.className = `gdiff-line-cmt-btn${existingCmt ? ' has-cmt' : ''}`;
      addBtn.title = existingCmt ? noteTitle : addTitle;
      addBtn.setAttribute('aria-label', L(`批注 ${it.fileObj.path}:${it.lineNo}`, `Comment on ${it.fileObj.path}:${it.lineNo}`));
      addBtn.textContent = existingCmt ? noteText : addText;
      lineEl.appendChild(addBtn);
    }

    frag.appendChild(lineEl);

    if (cKey) {
      let slotEl = null;
      if (isEditing || existingCmt) {
        slotEl = createDiffSlotElement(cKey, it.fileObj, ln, existingCmt, isEditing);
        frag.appendChild(slotEl);
      }
      viewRefs.mountedLines.set(cKey, {
        fileObj: it.fileObj,
        lineObj: ln,
        lineEl,
        addBtn,
        slotEl,
      });
    }
  }

  chunk.box.replaceChildren(frag);
  chunk.box.style.minHeight = '';
  chunk.mounted = true;
}

function unmountDiffChunk(chunk, commentsMap, viewRefs, measuredHeight = 0) {
  if (!chunk.mounted || chunkHasPinnedComments(chunk, commentsMap)) return;
  const h = measuredHeight > 0 ? measuredHeight : chunk.box.offsetHeight;
  if (h > 0) chunk.estH = h;
  const items = chunk.items;
  for (let i = 0; i < items.length; i++) {
    const cKey = items[i].cKey;
    if (cKey) viewRefs.mountedLines.delete(cKey);
  }
  chunk.box.style.minHeight = `${chunk.estH}px`;
  chunk.box.replaceChildren();
  chunk.mounted = false;
}

function syncVisibleDiffChunks(viewRefs) {
  if (!viewRefs?.streamEl?.isConnected || !viewRefs.useWindowing) return;
  const sRect = viewRefs.streamEl.getBoundingClientRect();
  if (sRect.height <= 0) return;
  const mountTop = sRect.top - DIFF_MOUNT_OVERSCAN_PX;
  const mountBot = sRect.bottom + DIFF_MOUNT_OVERSCAN_PX;
  const unmountTop = sRect.top - DIFF_UNMOUNT_OVERSCAN_PX;
  const unmountBot = sRect.bottom + DIFF_UNMOUNT_OVERSCAN_PX;
  const commentsMap = getCommentsMap(modalState.sessionId);
  const chunks = viewRefs.chunks;
  const toMount = [];
  const toUnmount = [];

  for (let i = 0; i < chunks.length; i++) {
    const chunk = chunks[i];
    const r = chunk.box.getBoundingClientRect();
    if (!chunk.mounted) {
      if ((r.bottom >= mountTop && r.top <= mountBot) || chunkHasPinnedComments(chunk, commentsMap)) {
        toMount.push(chunk);
      }
    } else if (r.bottom < unmountTop || r.top > unmountBot) {
      toUnmount.push({ chunk, height: Math.round(r.height) });
    }
  }

  for (let i = 0; i < toUnmount.length; i++) {
    unmountDiffChunk(toUnmount[i].chunk, commentsMap, viewRefs, toUnmount[i].height);
  }
  for (let i = 0; i < toMount.length; i++) {
    mountDiffChunk(toMount[i], commentsMap, viewRefs);
  }
}

function patchGitDiffCommentUI(affectedKeys = []) {
  if (!dialogEl || !modalState.open || !dialogView?.streamEl?.isConnected) {
    renderGitDiffDialog();
    return;
  }
  const sid = modalState.sessionId;
  const commentsMap = getCommentsMap(sid);
  const uniqueKeys = [...new Set(affectedKeys.filter(Boolean))];
  const affectedFiles = new Set();

  for (let i = 0; i < uniqueKeys.length; i++) {
    const cKey = uniqueKeys[i];
    const meta = dialogView.lineMeta.get(cKey);
    if (!meta) continue;
    affectedFiles.add(meta.fileObj.path);
    if (meta.chunk && !meta.chunk.mounted) {
      mountDiffChunk(meta.chunk, commentsMap, dialogView);
    }
    const lv = dialogView.mountedLines.get(cKey);
    if (!lv) continue;
    const existingCmt = commentsMap.get(cKey) || null;
    const isEditing = modalState.editingKey === cKey;
    lv.lineEl.classList.toggle('has-cmt', Boolean(existingCmt));
    if (lv.addBtn) {
      lv.addBtn.classList.toggle('has-cmt', Boolean(existingCmt));
      lv.addBtn.textContent = existingCmt ? L('✎ 已批注', '✎ Note') : L('+ 批注', '+ Note');
      lv.addBtn.title = existingCmt ? L('编辑此行批注', 'Edit comment on this line') : L('在此行添加批注', 'Add review comment on this line');
    }
    if (isEditing || existingCmt) {
      if (!lv.slotEl || !lv.slotEl.isConnected) {
        lv.slotEl = createDiffSlotElement(cKey, lv.fileObj, lv.lineObj, existingCmt, isEditing);
        lv.lineEl.after(lv.slotEl);
      } else if (isEditing) {
        lv.slotEl.replaceChildren(renderInlineCommentEditor(lv.fileObj, lv.lineObj, existingCmt));
      } else {
        lv.slotEl.replaceChildren(renderSavedCommentCard(existingCmt, lv.fileObj, lv.lineObj));
      }
    } else if (lv.slotEl) {
      lv.slotEl.remove();
      lv.slotEl = null;
    }
  }

  for (const filePath of affectedFiles) {
    let fCount = 0;
    for (const c of commentsMap.values()) {
      if (c.file === filePath) fCount++;
    }
    const cardRef = dialogView.fileCards.get(filePath);
    if (cardRef?.cmtBadgeEl) {
      cardRef.cmtBadgeEl.classList.toggle('ws-hidden', fCount === 0);
      if (fCount > 0) {
        cardRef.cmtBadgeEl.textContent = L(`${fCount} 批注`, `${fCount} note${fCount > 1 ? 's' : ''}`);
      }
    }
    const navRef = dialogView.navItems.get(filePath);
    if (navRef?.dotEl) {
      navRef.dotEl.classList.toggle('ws-hidden', fCount === 0);
      if (fCount > 0) navRef.dotEl.textContent = String(fCount);
    }
  }

  if (dialogView.footerSlot) {
    dialogView.footerSlot.replaceChildren(buildGitDiffFooter(sid, modalState.data, commentsMap));
  }
  syncHeaderDiffBadge();
}

function startEditingComment(fileObj, lineObj) {
  const side = lineObj.kind === 'del' ? 'old' : 'new';
  const line = side === 'old' ? lineObj.old_lineno : lineObj.new_lineno;
  if (!line) return;
  const key = makeCommentKey(fileObj.path, side, line);
  const existing = getCommentsMap(modalState.sessionId).get(key);
  const prevKey = modalState.editingKey;
  modalState.editingKey = key;
  modalState.draftText = existing ? existing.comment : '';
  patchGitDiffCommentUI([prevKey, key]);
  requestAnimationFrame(() => {
    const ta = dialogView?.mountedLines.get(key)?.slotEl?.querySelector('.gdiff-cmt-ta')
      || dialogEl?.querySelector('.gdiff-cmt-ta');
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
  const prevKey = modalState.editingKey;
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
  patchGitDiffCommentUI([prevKey, key]);
}

function removeInlineComment(key) {
  const map = getCommentsMap(modalState.sessionId);
  map.delete(key);
  if (modalState.editingKey === key) {
    modalState.editingKey = null;
    modalState.draftText = '';
  }
  patchGitDiffCommentUI([key]);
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
        const prevKey = modalState.editingKey;
        modalState.editingKey = null;
        modalState.draftText = '';
        patchGitDiffCommentUI([prevKey]);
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
          const prevKey = modalState.editingKey;
          modalState.editingKey = null;
          modalState.draftText = '';
          patchGitDiffCommentUI([prevKey]);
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

function buildDiffFileCard(fileObj, commentsMap, viewRefs, lineH) {
  const meta = statusBadgeMeta(fileObj.status);
  let fileCommentCount = 0;
  for (const c of commentsMap.values()) {
    if (c.file === fileObj.path) fileCommentCount++;
  }
  const copyPathBtn = h('button', {
    type: 'button',
    class: 'btn ghost xs gdiff-copy-path',
    'data-path': fileObj.path,
    title: L('复制相对路径', 'Copy relative path'),
  }, L('复制路径', 'Copy path'));

  const cmtBadgeEl = span(
    `tag gdiff-file-cmt-cnt${fileCommentCount > 0 ? '' : ' ws-hidden'}`,
    fileCommentCount > 0 ? L(`${fileCommentCount} 批注`, `${fileCommentCount} note${fileCommentCount > 1 ? 's' : ''}`) : '',
  );
  viewRefs.fileCards.set(fileObj.path, { cmtBadgeEl });

  const header = h('div', { class: 'gdiff-file-head' },
    h('div', { class: 'gdiff-file-title-row' },
      span(`gdiff-status-badge ${meta.cls}`, meta.code),
      h('span', { class: 'gdiff-file-path mono', title: fileObj.path },
        fileObj.old_path ? `${fileObj.old_path} → ${fileObj.path}` : fileObj.path),
      cmtBadgeEl),
    h('div', { class: 'gdiff-file-stats' },
      fileObj.insertions > 0 ? span('gdiff-stat-add tabular', `+${fileObj.insertions}`) : null,
      fileObj.deletions > 0 ? span('gdiff-stat-del tabular', `-${fileObj.deletions}`) : null,
      copyPathBtn),
  );

  let body;
  let truncNote = null;
  if (fileObj.binary) {
    body = h('div', { class: 'gdiff-file-note muted' },
      L('二进制文件改动（不支持行内文本对比）', 'Binary file changed (text diff unavailable)'));
  } else if (!Array.isArray(fileObj.hunks) || fileObj.hunks.length === 0) {
    body = h('div', { class: 'gdiff-file-note muted' },
      fileObj.truncated
        ? L('未跟踪文件超出总预览体积上限，已省略正文', 'Untracked file omitted due to preview size cap')
        : L('仅文件状态/重命名变更（无正文行差异）', 'Metadata or rename change only (no line changes)'));
  } else {
    const flat = [];
    for (const hunk of fileObj.hunks) {
      flat.push({ t: 'h', header: hunk.header });
      for (const ln of (hunk.lines || [])) {
        const side = ln.kind === 'del' ? 'old' : 'new';
        const lineNo = side === 'old' ? ln.old_lineno : ln.new_lineno;
        const cKey = lineNo ? makeCommentKey(fileObj.path, side, lineNo) : '';
        const item = {
          t: 'l',
          fileObj,
          lineObj: ln,
          lineNo,
          cKey,
          prefix: ln.kind === 'add' ? '+' : (ln.kind === 'del' ? '-' : ' '),
          oldText: ln.old_lineno != null ? String(ln.old_lineno) : '',
          newText: ln.new_lineno != null ? String(ln.new_lineno) : '',
          contentText: ln.content || ' ',
        };
        flat.push(item);
      }
    }

    const inner = document.createElement('div');
    inner.className = 'gdiff-hunks-inner';
    for (let i = 0; i < flat.length; i += DIFF_CHUNK_ROWS) {
      const slice = flat.slice(i, i + DIFF_CHUNK_ROWS);
      let baseEstH = 0;
      for (let j = 0; j < slice.length; j++) {
        baseEstH += slice[j].t === 'h' ? DIFF_HUNK_HDR_HEIGHT : lineH;
      }
      const box = document.createElement('div');
      box.className = 'gdiff-chunk-box';
      if (viewRefs.useWindowing) box.style.minHeight = `${baseEstH}px`;
      const chunk = { box, items: slice, baseEstH, estH: baseEstH, mounted: false };
      for (let j = 0; j < slice.length; j++) {
        const it = slice[j];
        if (it.cKey) {
          viewRefs.lineMeta.set(it.cKey, { fileObj, lineObj: it.lineObj, chunk });
        }
      }
      if (!viewRefs.useWindowing) {
        mountDiffChunk(chunk, commentsMap, viewRefs);
      }
      inner.appendChild(box);
      viewRefs.chunks.push(chunk);
    }

    const hunksWrap = document.createElement('div');
    hunksWrap.className = 'gdiff-hunks';
    hunksWrap.appendChild(inner);
    body = hunksWrap;

    if (fileObj.truncated) {
      truncNote = h('div', { class: 'gdiff-file-note warn' },
        L('该文件差异较长，已截断显示前部内容', 'File diff truncated to keep viewer responsive'));
    }
  }

  return h('section', {
    class: 'gdiff-file-card',
    'data-file-path': fileObj.path,
  }, header, body, truncNote);
}

function populateDiffStream(streamEl, visibleFiles, commentsMap, viewRefs) {
  if (viewRefs.scrollRaf) {
    cancelAnimationFrame(viewRefs.scrollRaf);
    viewRefs.scrollRaf = 0;
  }
  viewRefs.chunks = [];
  viewRefs.mountedLines.clear();
  viewRefs.lineMeta.clear();
  viewRefs.fileCards.clear();

  let totalLines = 0;
  for (let i = 0; i < visibleFiles.length; i++) {
    const hunks = visibleFiles[i]?.hunks || [];
    for (let j = 0; j < hunks.length; j++) {
      totalLines += (hunks[j]?.lines || []).length;
    }
  }
  viewRefs.useWindowing = totalLines > DIFF_WINDOW_THRESHOLD_LINES;

  const isMob = typeof window !== 'undefined' && window.innerWidth <= 768;
  const lineH = isMob ? 20 : 21;
  const frag = document.createDocumentFragment();
  for (let i = 0; i < visibleFiles.length; i++) {
    frag.appendChild(buildDiffFileCard(visibleFiles[i], commentsMap, viewRefs, lineH));
  }
  streamEl.replaceChildren(frag);
  if (viewRefs.useWindowing) {
    syncVisibleDiffChunks(viewRefs);
  }
}

function selectGitDiffFile(nextPath) {
  const pathStr = nextPath || '';
  if (!dialogView?.streamEl?.isConnected || !Array.isArray(modalState.data?.files)) {
    modalState.selectedFile = pathStr;
    renderGitDiffDialog();
    return;
  }
  modalState.selectedFile = pathStr;
  if (dialogView.allNavBtn) {
    dialogView.allNavBtn.classList.toggle('is-active', !pathStr);
  }
  for (const [fPath, navRef] of dialogView.navItems.entries()) {
    navRef.btnEl?.classList.toggle('is-active', pathStr === fPath);
  }
  const files = modalState.data.files;
  const visibleFiles = pathStr ? files.filter((f) => f.path === pathStr) : files;
  const commentsMap = getCommentsMap(modalState.sessionId);
  dialogView.streamEl.scrollTop = 0;
  populateDiffStream(dialogView.streamEl, visibleFiles, commentsMap, dialogView);
}

function renderGitDiffDialog() {
  if (!dialogEl || !modalState.open) return;
  if (dialogView?.scrollRaf) {
    cancelAnimationFrame(dialogView.scrollRaf);
    dialogView.scrollRaf = 0;
  }
  const sid = modalState.sessionId;
  const s = S.sessions.get(sid);
  const hid = s ? hostOf(s) : 'local';
  const hostLbl = isRemoteHost(hid) ? hostDisplayName(hid) : L('本机', 'Local');
  const sessTitle = s ? sessionLabel(s) : sid;
  const d = modalState.data;
  const commentsMap = getCommentsMap(sid);
  const viewRefs = {
    streamEl: null,
    footerSlot: null,
    wrapBtn: null,
    allNavBtn: null,
    useWindowing: false,
    scrollRaf: 0,
    chunks: [],
    mountedLines: new Map(),
    lineMeta: new Map(),
    fileCards: new Map(),
    navItems: new Map(),
  };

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
      if (dialogView?.streamEl?.isConnected) {
        dialogView.streamEl.classList.toggle('is-wrap', modalState.wrapLines);
        wrapBtn.classList.toggle('primary', modalState.wrapLines);
        wrapBtn.textContent = modalState.wrapLines ? L('自动换行：开', 'Wrap: On') : L('自动换行', 'Wrap');
        if (!modalState.wrapLines && dialogView.chunks) {
          for (let i = 0; i < dialogView.chunks.length; i++) {
            const ch = dialogView.chunks[i];
            if (!ch.mounted) {
              ch.estH = ch.baseEstH;
              ch.box.style.minHeight = `${ch.baseEstH}px`;
            }
          }
        }
        syncVisibleDiffChunks(dialogView);
      } else {
        renderGitDiffDialog();
      }
    },
  });
  viewRefs.wrapBtn = wrapBtn;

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
      onclick: () => selectGitDiffFile(''),
    },
    span('gdiff-file-nav-name', L(`全部变更文件 (${files.length})`, `All changed files (${files.length})`)));
    viewRefs.allNavBtn = allBtn;

    const fileItems = files.map((f) => {
      const meta = statusBadgeMeta(f.status);
      let fCmts = 0;
      for (const c of commentsMap.values()) {
        if (c.file === f.path) fCmts++;
      }
      const isAct = modalState.selectedFile === f.path;
      const dotEl = span(`gdiff-nav-cmt-dot tabular${fCmts > 0 ? '' : ' ws-hidden'}`, fCmts > 0 ? String(fCmts) : '');
      const btnEl = h('button', {
        type: 'button',
        class: `gdiff-file-nav-item${isAct ? ' is-active' : ''}`,
        title: f.path,
        onclick: () => selectGitDiffFile(modalState.selectedFile === f.path ? '' : f.path),
      },
      span(`gdiff-status-badge ${meta.cls}`, meta.code),
      span('gdiff-file-nav-name mono trunc', f.path),
      dotEl,
      span('gdiff-file-nav-nums tabular',
        f.insertions > 0 ? span('gdiff-stat-add', `+${f.insertions}`) : null,
        f.deletions > 0 ? span('gdiff-stat-del', `-${f.deletions}`) : null));
      viewRefs.navItems.set(f.path, { btnEl, dotEl });
      return btnEl;
    });

    const sidebar = h('aside', { class: 'gdiff-sidebar', 'aria-label': L('变更文件列表', 'Changed files') },
      allBtn,
      fileItems);

    const diffStream = h('div', { class: `gdiff-stream${modalState.wrapLines ? ' is-wrap' : ''}` });
    diffStream.addEventListener('click', (e) => {
      const copyBtn = e.target.closest('.gdiff-copy-path');
      if (copyBtn && diffStream.contains(copyBtn)) {
        const p = copyBtn.dataset.path;
        if (p) copyText(p, copyBtn);
        return;
      }
      const trigger = e.target.closest('.gdiff-ln, .gdiff-line-cmt-btn');
      if (!trigger || !diffStream.contains(trigger)) return;
      const lineEl = trigger.closest('.gdiff-line');
      const cKey = lineEl?.dataset?.cmtKey;
      if (!cKey || !dialogView) return;
      const meta = dialogView.lineMeta.get(cKey);
      if (meta) startEditingComment(meta.fileObj, meta.lineObj);
    });
    diffStream.addEventListener('scroll', () => {
      if (!viewRefs.useWindowing || viewRefs.scrollRaf) return;
      viewRefs.scrollRaf = requestAnimationFrame(() => {
        viewRefs.scrollRaf = 0;
        syncVisibleDiffChunks(viewRefs);
      });
    }, { passive: true });
    viewRefs.streamEl = diffStream;

    mainBody = h('div', { class: 'gdiff-split' }, sidebar, diffStream);
    viewRefs.pendingVisibleFiles = visibleFiles;
  }

  const footerSlot = h('div', { class: 'gdiff-foot-slot' }, buildGitDiffFooter(sid, d, commentsMap));
  viewRefs.footerSlot = footerSlot;
  dialogView = viewRefs;

  dialogEl.replaceChildren(
    h('div', { class: 'gdiff-shell' },
      h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
      topBar,
      mainBody,
      footerSlot),
  );
  if (viewRefs.streamEl && viewRefs.pendingVisibleFiles) {
    populateDiffStream(viewRefs.streamEl, viewRefs.pendingVisibleFiles, commentsMap, viewRefs);
    delete viewRefs.pendingVisibleFiles;
  }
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
