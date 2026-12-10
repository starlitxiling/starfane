// starfane standalone Markdown file preview controller (`/api/files/view`)
import { THEME_KEY } from './constants.js';
import { copyText, h, span } from './dom.js';
import { L } from './i18n.js';
import { renderMarkdown } from './markdown.js';

function applyThemeState(theme) {
  const clean = theme === 'dark' ? 'dark' : 'light';
  document.documentElement.dataset.theme = clean;
  const themeBtn = document.getElementById('btn-theme');
  if (themeBtn) {
    themeBtn.textContent = clean === 'dark' ? '☾' : '☀';
    themeBtn.title = clean === 'dark' ? L('切换到浅色', 'Switch to light theme') : L('切换到深色', 'Switch to dark theme');
  }
}

function initThemeToggle() {
  let current = document.documentElement.dataset.theme || 'light';
  try {
    const saved = localStorage.getItem(THEME_KEY);
    if (saved === 'dark' || saved === 'light') current = saved;
  } catch { /* ignore */ }
  applyThemeState(current);
  const themeBtn = document.getElementById('btn-theme');
  if (themeBtn) {
    themeBtn.addEventListener('click', () => {
      const next = document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark';
      try { localStorage.setItem(THEME_KEY, next); } catch { /* ignore */ }
      applyThemeState(next);
    });
  }
}

function extractYamlFrontmatter(src) {
  const text = String(src || '').replace(/\r\n?/g, '\n');
  const m = text.match(/^---\n([\s\S]*?\n)?---\n?/);
  if (!m) return { frontmatter: null, body: text };
  const inner = (m[1] || '').trim();
  if (!inner) return { frontmatter: null, body: text.slice(m[0].length) };
  return { frontmatter: inner, body: text.slice(m[0].length) };
}

function normalizePosixPath(pathStr) {
  const isAbs = pathStr.startsWith('/');
  const parts = pathStr.split('/');
  const stack = [];
  for (const seg of parts) {
    if (!seg || seg === '.') continue;
    if (seg === '..') {
      if (stack.length && stack[stack.length - 1] !== '..') stack.pop();
      else if (!isAbs) stack.push('..');
    } else {
      stack.push(seg);
    }
  }
  return (isAbs ? '/' : '') + stack.join('/');
}

function dirNameOf(filePath) {
  const idx = filePath.lastIndexOf('/');
  return idx >= 0 ? filePath.slice(0, idx) || '/' : '';
}

function splitHrefSuffix(rawHref) {
  const s = String(rawHref || '').trim();
  const hashIdx = s.indexOf('#');
  const qIdx = s.indexOf('?');
  let cut = -1;
  if (qIdx >= 0 && hashIdx >= 0) cut = Math.min(qIdx, hashIdx);
  else cut = qIdx >= 0 ? qIdx : hashIdx;
  if (cut < 0) return { pathPart: s, suffix: '' };
  return { pathPart: s.slice(0, cut), suffix: s.slice(cut) };
}

function parseLineFragment(frag) {
  const m = String(frag || '').match(/^#L(\d+)(?:-L?(\d+))?$/i);
  if (!m) return { line: null, end: null, restFrag: frag || '' };
  return { line: m[1], end: m[2] || null, restFrag: '' };
}

function slugifyHeading(text) {
  return String(text || '')
    .trim()
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s_-]+/gu, '')
    .replace(/\s+/g, '-');
}

function resolveDocTargetPath(baseFilePath, relPath) {
  let clean = relPath;
  try { clean = decodeURIComponent(clean); } catch { /* keep raw */ }
  if (clean.startsWith('/')) return normalizePosixPath(clean);
  const baseDir = dirNameOf(baseFilePath);
  if (!baseDir) return normalizePosixPath(clean);
  return normalizePosixPath(`${baseDir}/${clean}`);
}

function buildViewUrl(targetPath, sessionId, fragment = '', extraParams = null) {
  const { line, end, restFrag } = parseLineFragment(fragment);
  const qs = new URLSearchParams();
  qs.set('path', targetPath);
  if (line) qs.set('line', line);
  if (end) qs.set('end', end);
  if (sessionId) qs.set('session_id', sessionId);
  if (extraParams) {
    for (const [k, v] of Object.entries(extraParams)) {
      if (v !== undefined && v !== null && v !== '') qs.set(k, String(v));
    }
  }
  return `/api/files/view?${qs.toString()}${restFrag}`;
}

function buildResolvers(baseFilePath, sessionId, headings) {
  const resolveHeadingAnchor = (rawHash) => {
    const targetSlug = slugifyHeading(decodeURIComponent(rawHash.replace(/^#/, '')));
    if (!targetSlug) return rawHash;
    const hit = headings.find((hd) => hd.id === rawHash.slice(1) || slugifyHeading(hd.text) === targetSlug);
    return hit ? `#${hit.id}` : rawHash;
  };

  const resolveLink = (rawHref) => {
    const href = String(rawHref || '').trim();
    if (!href) return null;
    if (href.startsWith('#')) return resolveHeadingAnchor(href);
    if (/^file:\/\/(?:localhost)?\//i.test(href)) {
      const noScheme = href.replace(/^file:\/\/(?:localhost)?/i, '');
      const { pathPart, suffix } = splitHrefSuffix(noScheme);
      const hashPart = suffix.startsWith('#') ? suffix : (suffix.includes('#') ? suffix.slice(suffix.indexOf('#')) : '');
      try {
        return buildViewUrl(decodeURIComponent(pathPart), sessionId, hashPart);
      } catch {
        return buildViewUrl(pathPart, sessionId, hashPart);
      }
    }
    if (/^(?:mailto:|tel:|javascript:|data:)/i.test(href)) return null;
    const { pathPart, suffix } = splitHrefSuffix(href);
    if (!pathPart) return suffix ? resolveHeadingAnchor(suffix) : null;
    const hashPart = suffix.startsWith('#') ? suffix : '';
    const resolved = resolveDocTargetPath(baseFilePath, pathPart);
    return buildViewUrl(resolved, sessionId, hashPart);
  };

  const resolveImage = (rawSrc) => {
    const src = String(rawSrc || '').trim();
    if (!src) return null;
    if (/^data:image\//i.test(src)) return src;
    if (/^https?:\/\//i.test(src)) return src;
    const toImgUrl = (targetPath) => {
      const cleanPath = String(targetPath || '');
      const isSvg = /\.svg$/i.test(cleanPath);
      return buildViewUrl(cleanPath, sessionId, '', isSvg ? { raw: '1' } : null);
    };
    if (/^file:\/\/(?:localhost)?\//i.test(src)) {
      const noScheme = src.replace(/^file:\/\/(?:localhost)?/i, '');
      const { pathPart } = splitHrefSuffix(noScheme);
      try {
        return toImgUrl(decodeURIComponent(pathPart));
      } catch {
        return toImgUrl(pathPart);
      }
    }
    const { pathPart } = splitHrefSuffix(src);
    if (!pathPart) return null;
    const resolved = resolveDocTargetPath(baseFilePath, pathPart);
    return toImgUrl(resolved);
  };

  return { resolveLink, resolveImage, resolveHeadingAnchor };
}

function buildToc(tocEl, headings) {
  if (!tocEl || headings.length < 2) {
    if (tocEl) tocEl.hidden = true;
    return null;
  }
  const minLvl = headings.reduce((acc, item) => Math.min(acc, item.level), 6);
  const linkById = new Map();
  const listEl = h('nav', { class: 'mdp-toc-list', 'aria-label': L('文档目录', 'Document outline') },
    headings.map((item) => {
      const depth = Math.min(3, Math.max(0, item.level - minLvl));
      const a = h('a', {
        href: `#${item.id}`,
        class: `mdp-toc-item mdp-toc-d${depth}`,
        'data-hid': item.id,
        onclick: (e) => {
          e.preventDefault();
          const target = document.getElementById(item.id);
          if (target) {
            target.scrollIntoView({ behavior: 'smooth', block: 'start' });
            setActiveToc(item.id);
          }
          if (window.innerWidth < 1180) tocEl.classList.remove('is-open');
        },
      }, item.text);
      linkById.set(item.id, a);
      return a;
    }),
  );

  const hdrEl = document.querySelector('.mdp-hdr');
  const headingEls = headings
    .map((hd) => ({ id: hd.id, el: document.getElementById(hd.id) }))
    .filter((item) => item.el);
  let lastActiveId = null;
  const setActiveToc = (activeId) => {
    if (activeId === lastActiveId) return;
    if (lastActiveId !== null) {
      const prevEl = linkById.get(lastActiveId);
      if (prevEl) prevEl.classList.remove('is-active');
    } else {
      for (const el of linkById.values()) el.classList.remove('is-active');
    }
    const nextEl = linkById.get(activeId);
    if (nextEl) nextEl.classList.add('is-active');
    lastActiveId = activeId;
  };

  tocEl.replaceChildren(
    h('div', { class: 'mdp-toc-head' },
      span('mdp-toc-title', L('目录', 'Outline')),
      span('mdp-toc-cnt', String(headings.length))),
    listEl,
  );
  tocEl.hidden = false;
  setActiveToc(headings[0].id);

  let spyRaf = 0;
  window.addEventListener('scroll', () => {
    if (spyRaf) return;
    spyRaf = requestAnimationFrame(() => {
      spyRaf = 0;
      if (!headingEls.length) return;
      const spyTop = (hdrEl?.getBoundingClientRect().height || 64) + 32;
      let lo = 0;
      let hi = headingEls.length - 1;
      let bestIdx = 0;
      while (lo <= hi) {
        const mid = (lo + hi) >>> 1;
        if (headingEls[mid].el.getBoundingClientRect().top <= spyTop) {
          bestIdx = mid;
          lo = mid + 1;
        } else {
          hi = mid - 1;
        }
      }
      setActiveToc(headingEls[bestIdx].id);
    });
  }, { passive: true });

  return { setActiveToc };
}

function init() {
  initThemeToggle();

  const payloadEl = document.getElementById('md-payload');
  let payload = {};
  try {
    payload = JSON.parse(payloadEl?.textContent || '{}');
  } catch (err) {
    console.error('Failed to parse markdown preview payload:', err);
  }

  const rawText = String(payload.text || '');
  const filePath = String(payload.filePath || '');
  const sessionId = String(payload.sessionId || '');
  const lineStart = payload.lineStart ? Number(payload.lineStart) : null;

  const { frontmatter, body } = extractYamlFrontmatter(rawText);
  const fmSlot = document.getElementById('md-fm-slot');
  if (frontmatter && fmSlot) {
    fmSlot.replaceChildren(h('details', { class: 'mdp-fm' },
      h('summary', null, L('文档属性（Frontmatter）', 'Frontmatter')),
      h('pre', { class: 'md-code-pre' }, frontmatter)));
  }

  const headings = [];
  const { resolveLink, resolveImage, resolveHeadingAnchor } = buildResolvers(filePath, sessionId, headings);
  const mdBodyEl = document.getElementById('md-body');
  if (mdBodyEl) {
    const rendered = renderMarkdown(body, { docMode: true, headings, resolveLink, resolveImage });
    mdBodyEl.replaceChildren(...rendered.childNodes);
  }

  // Smooth in-page heading navigation
  mdBodyEl?.addEventListener('click', (e) => {
    const a = e.target.closest?.('a.md-anchor-link');
    if (!a) return;
    const targetId = resolveHeadingAnchor(a.getAttribute('href') || '').replace(/^#/, '');
    const target = targetId ? document.getElementById(targetId) : null;
    if (target) {
      e.preventDefault();
      target.scrollIntoView({ behavior: 'smooth', block: 'start' });
    }
  });

  const tocEl = document.getElementById('mdp-toc');
  const tocBtn = document.getElementById('btn-toc');
  const hdrEl = document.querySelector('.mdp-hdr');
  const syncHeaderHeight = () => {
    if (!hdrEl) return;
    document.documentElement.style.setProperty('--mdp-hdr-h', `${Math.ceil(hdrEl.getBoundingClientRect().height)}px`);
  };
  syncHeaderHeight();
  if (hdrEl && typeof ResizeObserver === 'function') {
    new ResizeObserver(syncHeaderHeight).observe(hdrEl);
  }
  window.addEventListener('resize', syncHeaderHeight, { passive: true });

  const layoutEl = document.querySelector('.mdp-layout');
  const hasToc = headings.length >= 2;
  if (layoutEl) layoutEl.classList.toggle('has-toc', hasToc);
  buildToc(tocEl, headings);
  if (tocBtn) {
    tocBtn.hidden = !hasToc;
    tocBtn.addEventListener('click', () => {
      syncHeaderHeight();
      tocEl?.classList.toggle('is-open');
    });
    document.addEventListener('click', (e) => {
      if (window.innerWidth >= 1180 || !tocEl?.classList.contains('is-open')) return;
      if (tocEl.contains(e.target) || tocBtn.contains(e.target)) return;
      tocEl.classList.remove('is-open');
    });
  }

  const readBtn = document.getElementById('btn-mode-read');
  const rawBtn = document.getElementById('btn-mode-raw');
  const lineBtn = document.getElementById('btn-line-jump');
  const mdStage = document.getElementById('md-stage');
  const rawPane = document.getElementById('raw-pane');

  const setMode = (mode, scrollLine = null) => {
    const isRaw = mode === 'raw';
    if (readBtn) readBtn.classList.toggle('on', !isRaw);
    if (rawBtn) rawBtn.classList.toggle('on', isRaw);
    if (mdStage) mdStage.hidden = isRaw;
    if (rawPane) rawPane.hidden = !isRaw;
    if (tocBtn) tocBtn.hidden = isRaw || !hasToc;
    if (isRaw && scrollLine) {
      const row = document.getElementById(`L${scrollLine}`);
      if (row) requestAnimationFrame(() => row.scrollIntoView({ block: 'center' }));
    }
  };

  readBtn?.addEventListener('click', () => setMode('read'));
  rawBtn?.addEventListener('click', () => setMode('raw', lineStart));
  lineBtn?.addEventListener('click', () => setMode('raw', lineStart));

  const copyRawBtn = document.getElementById('btn-copy-raw');
  copyRawBtn?.addEventListener('click', () => copyText(rawText, copyRawBtn));

  const params = new URLSearchParams(window.location.search);
  if (params.get('raw') === '1' || window.location.hash.startsWith('#L')) {
    const hashLine = window.location.hash.match(/^#L(\d+)/)?.[1];
    setMode('raw', hashLine ? Number(hashLine) : lineStart);
  }
}

init();
