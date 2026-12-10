// starfane web console — self-hosted lazy KaTeX math renderer & safe LaTeX scanner
import { copyText, h, span } from './dom.js';
import { L } from './i18n.js';
import { UI } from './store.js';

const KATEX_CSS_HREF = '/assets/vendor/katex/katex.min.css';
const KATEX_JS_SRC = '/assets/vendor/katex/katex.min.js';
const MATH_SLOT_PREFIX = '\uE000M';
const MATH_SLOT_SUFFIX = '\uE001';
const MATH_ESC_DOLLAR = '\uE000ESC$\uE001';

const EAGER_MATH_PER_TICK = 24;

let katexLoadPromise = null;
const pendingNodes = [];
let eagerCountInTick = 0;
let eagerResetScheduled = false;
let mathObserver = null;

const GREEK_FALLBACK = {
  alpha: 'α', beta: 'β', gamma: 'γ', delta: 'δ', epsilon: 'ε', varepsilon: 'ε',
  zeta: 'ζ', eta: 'η', theta: 'θ', vartheta: 'θ', iota: 'ι', kappa: 'κ',
  lambda: 'λ', mu: 'μ', nu: 'ν', xi: 'ξ', pi: 'π', rho: 'ρ',
  sigma: 'σ', tau: 'τ', upsilon: 'υ', phi: 'φ', varphi: 'φ', chi: 'χ',
  psi: 'ψ', omega: 'ω',
  Gamma: 'Γ', Delta: 'Δ', Theta: 'Θ', Lambda: 'Λ', Xi: 'Ξ',
  Pi: 'Π', Sigma: 'Σ', Phi: 'Φ', Psi: 'Ψ', Omega: 'Ω',
};

const CMD_FALLBACK = {
  sim: '∼', simeq: '≃', approx: '≈', equiv: '≡', cong: '≅',
  dots: '…', ldots: '…', cdots: '⋯', vdots: '⋮',
  times: '×', div: '÷', pm: '±', mp: '∓', cdot: '·', ast: '∗',
  le: '≤', leq: '≤', ge: '≥', geq: '≥', ne: '≠', neq: '≠',
  ll: '≪', gg: '≫', in: '∈', notin: '∉', subset: '⊂', subseteq: '⊆',
  to: '→', rightarrow: '→', leftarrow: '←', Rightarrow: '⇒', Leftarrow: '⇐',
  leftrightarrow: '↔', Leftrightarrow: '⇔', mapsto: '↦',
  infty: '∞', partial: '∂', nabla: '∇', forall: '∀', exists: '∃',
  sum: '∑', prod: '∏', int: '∫', cap: '∩', cup: '∪',
};

/**
 * Lightweight readable Unicode fallback shown briefly while self-hosted KaTeX loads
 * (or if loading ever fails).
 */
export function prettyMathFallback(tex) {
  let s = String(tex || '').trim();
  if (!s) return '';
  s = s.replace(/\\(?:text|mathrm|mathbf|mathit|mathsf|mathtt|mathbb|mathcal|boldsymbol|operatorname)\{([^{}]*)\}/g, '$1');
  s = s.replace(/\\([A-Za-z]+)/g, (full, cmd) => (
    GREEK_FALLBACK[cmd] || CMD_FALLBACK[cmd] || (cmd === ' ' ? ' ' : full)
  ));
  s = s.replace(/\^\{([^{}]+)\}/g, '^$1').replace(/_\{([^{}]+)\}/g, '_$1');
  s = s.replace(/\^2\b/g, '²').replace(/\^3\b/g, '³');
  s = s.replace(/[{}]/g, '');
  return s;
}

function katexOptions(displayMode) {
  return {
    displayMode: Boolean(displayMode),
    throwOnError: false,
    strict: false,
    trust: false,
    output: 'html',
  };
}

function ensureMathObserver() {
  if (mathObserver || typeof IntersectionObserver === 'undefined') return mathObserver;
  mathObserver = new IntersectionObserver((entries) => {
    for (let i = 0; i < entries.length; i++) {
      const entry = entries[i];
      if (!entry.isIntersecting) continue;
      const el = entry.target;
      mathObserver.unobserve(el);
      if (typeof window === 'undefined' || !window.katex?.render) continue;
      if (!el.classList.contains('is-pending')) continue;
      const spec = el._mathSpec;
      const tex = spec ? spec.tex : (el.dataset?.tex || '');
      const display = spec ? spec.display : el.classList.contains('md-math-block');
      renderKatexInto(el, tex, display);
    }
  }, { rootMargin: '600px 0px' });
  return mathObserver;
}

function noteEagerMathSlot() {
  eagerCountInTick++;
  if (!eagerResetScheduled) {
    eagerResetScheduled = true;
    queueMicrotask(() => {
      eagerCountInTick = 0;
      eagerResetScheduled = false;
    });
  }
}

function renderKatexInto(el, tex, display) {
  if (!el || typeof window === 'undefined' || !window.katex?.render) return false;
  if (mathObserver) mathObserver.unobserve(el);
  el._mathSpec = null;
  el.classList.remove('is-pending');
  el.setAttribute('aria-label', tex);
  window.katex.render(tex, el, katexOptions(display));
  return true;
}

/**
 * Synchronously hydrate any lazy-deferred KaTeX formulas inside `rootEl` (e.g., before outline jump).
 */
export function hydrateMathInElement(rootEl) {
  if (!rootEl || typeof window === 'undefined' || !window.katex?.render) return 0;
  let count = 0;
  if (rootEl.classList?.contains('md-math') && rootEl.classList.contains('is-pending')) {
    const spec = rootEl._mathSpec;
    const tex = spec ? spec.tex : (rootEl.dataset?.tex || '');
    const display = spec ? spec.display : rootEl.classList.contains('md-math-block');
    if (renderKatexInto(rootEl, tex, display)) count++;
  }
  const nodes = rootEl.querySelectorAll ? rootEl.querySelectorAll('.md-math.is-pending') : [];
  for (let i = 0; i < nodes.length; i++) {
    const el = nodes[i];
    const spec = el._mathSpec;
    const tex = spec ? spec.tex : (el.dataset?.tex || '');
    const display = spec ? spec.display : el.classList.contains('md-math-block');
    if (renderKatexInto(el, tex, display)) count++;
  }
  return count;
}

function flushPendingMath() {
  if (typeof document === 'undefined' || !window.katex?.render || !pendingNodes.length) return;
  const vp = document.querySelector('.term-viewport');
  const shouldStickBottom = Boolean(
    vp
    && Date.now() >= (UI?.jumpLockUntil || 0)
    && (vp.scrollHeight - vp.scrollTop - vp.clientHeight < 64),
  );
  const batch = pendingNodes.splice(0, pendingNodes.length);
  const connected = [];
  for (let i = 0; i < batch.length; i++) {
    if (batch[i]?.el?.isConnected) connected.push(batch[i]);
  }
  const obs = typeof IntersectionObserver !== 'undefined' && connected.length > EAGER_MATH_PER_TICK
    ? ensureMathObserver()
    : null;
  const eagerStart = obs ? Math.max(0, connected.length - EAGER_MATH_PER_TICK) : 0;
  for (let i = 0; i < connected.length; i++) {
    const item = connected[i];
    if (i < eagerStart && obs) {
      item.el._mathSpec = { tex: item.tex, display: item.display };
      obs.observe(item.el);
    } else {
      renderKatexInto(item.el, item.tex, item.display);
    }
  }
  if (vp && shouldStickBottom) {
    requestAnimationFrame(() => {
      if (!vp.isConnected || Date.now() < (UI?.jumpLockUntil || 0)) return;
      vp.scrollTop = vp.scrollHeight;
    });
  }
}

/**
 * Lazy-load self-hosted `/assets/vendor/katex/katex.min.{css,js}` exactly once on first math encounter.
 */
export function ensureKatexLoaded() {
  if (typeof window === 'undefined' || typeof document === 'undefined') return Promise.resolve(null);
  if (window.katex?.render) {
    flushPendingMath();
    return Promise.resolve(window.katex);
  }
  if (katexLoadPromise) return katexLoadPromise;

  const ensureStylesheet = () => new Promise((resolve) => {
    let link = document.querySelector(`link[data-katex-css], link[href="${KATEX_CSS_HREF}"]`);
    if (link) {
      if (link.sheet || link.dataset.loaded === '1') { resolve(); return; }
      link.addEventListener('load', () => { link.dataset.loaded = '1'; resolve(); }, { once: true });
      link.addEventListener('error', () => resolve(), { once: true });
      setTimeout(resolve, 1500);
      return;
    }
    link = document.createElement('link');
    link.rel = 'stylesheet';
    link.href = KATEX_CSS_HREF;
    link.fetchPriority = 'high';
    link.dataset.katexCss = '1';
    link.addEventListener('load', () => { link.dataset.loaded = '1'; resolve(); }, { once: true });
    link.addEventListener('error', () => resolve(), { once: true });
    document.head.appendChild(link);
    setTimeout(resolve, 1500);
  });

  const ensureScript = () => new Promise((resolve) => {
    if (window.katex?.render) { resolve(window.katex); return; }
    let script = document.querySelector(`script[data-katex-js], script[src="${KATEX_JS_SRC}"]`);
    if (script) {
      if (script.dataset.loaded === '1') { resolve(window.katex || null); return; }
      script.addEventListener('load', () => { script.dataset.loaded = '1'; resolve(window.katex || null); }, { once: true });
      script.addEventListener('error', () => resolve(null), { once: true });
      setTimeout(() => resolve(window.katex || null), 4000);
      return;
    }
    script = document.createElement('script');
    script.src = KATEX_JS_SRC;
    script.async = true;
    script.fetchPriority = 'high';
    script.dataset.katexJs = '1';
    let settled = false;
    const finish = (val) => {
      if (settled) return;
      settled = true;
      clearTimeout(guardTimer);
      resolve(val);
    };
    const guardTimer = setTimeout(() => finish(window.katex || null), 10000);
    script.addEventListener('load', () => { script.dataset.loaded = '1'; finish(window.katex || null); }, { once: true });
    script.addEventListener('error', () => finish(null), { once: true });
    document.head.appendChild(script);
  });

  katexLoadPromise = Promise.all([ensureStylesheet(), ensureScript()])
    .then(([, katex]) => {
      if (katex?.render) flushPendingMath();
      else katexLoadPromise = null;
      return katex || null;
    })
    .catch(() => {
      katexLoadPromise = null;
      return null;
    });

  return katexLoadPromise;
}

export function renderMathNode(tex, display = false) {
  const cleanTex = String(tex ?? '').trim();
  const mathEl = h(display ? 'div' : 'span', {
    class: `md-math ${display ? 'md-math-block' : 'md-math-inline'}`,
    'data-tex': cleanTex,
  });

  if (typeof window !== 'undefined' && window.katex?.render) {
    if (eagerCountInTick < EAGER_MATH_PER_TICK || typeof IntersectionObserver === 'undefined') {
      noteEagerMathSlot();
      renderKatexInto(mathEl, cleanTex, display);
    } else {
      mathEl.classList.add('is-pending');
      mathEl.textContent = prettyMathFallback(cleanTex);
      mathEl._mathSpec = { tex: cleanTex, display: Boolean(display) };
      ensureMathObserver().observe(mathEl);
    }
  } else {
    mathEl.classList.add('is-pending');
    mathEl.textContent = prettyMathFallback(cleanTex);
    mathEl._mathSpec = { tex: cleanTex, display: Boolean(display) };
    if (typeof document !== 'undefined') {
      if (pendingNodes.length > 64) {
        let w = 0;
        for (let i = 0; i < pendingNodes.length; i++) {
          if (pendingNodes[i]?.el?.isConnected) pendingNodes[w++] = pendingNodes[i];
        }
        pendingNodes.length = w;
      }
      pendingNodes.push({ el: mathEl, tex: cleanTex, display: Boolean(display) });
      ensureKatexLoaded();
    }
  }

  if (!display) return mathEl;

  const copyBtn = h('button', {
    type: 'button',
    class: 'btn ghost xs md-math-copy-btn',
    title: L('复制 LaTeX 源码', 'Copy LaTeX source'),
    onclick: (e) => {
      e.stopPropagation();
      copyText(cleanTex, e.currentTarget);
    },
  }, span(null, L('复制 LaTeX', 'Copy TeX')));

  return h('div', { class: 'md-math-block-wrap' }, copyBtn, mathEl);
}

const SHELL_FIND_FLAG_RE = /(?:^|\s)-(?:name|iname|path|type|o|a|not|maxdepth|mindepth|regex|print0?|exec)\b/;
const SHELL_WILDCARD_QUOTE_RE = /'[^']*[*?][^']*'/;
const SHELL_CMD_RE = /(?:^|\s|;|\||&&)(?:ls|cd|cat|grep|find|echo|awk|sed|rm|cp|mv|git|curl|rg|wc|head|tail|sort|xargs)\b/;
const ENV_PATH_BODY_RE = /^(?:[A-Z_][A-Z0-9_]*\/[^\s]*|\{[A-Za-z_][A-Za-z0-9_]*\}\/[^\s]*)$/;

export function isLikelyShellExpr(body) {
  const s = String(body || '');
  return SHELL_FIND_FLAG_RE.test(s) || SHELL_WILDCARD_QUOTE_RE.test(s) || SHELL_CMD_RE.test(s);
}

export function isLikelyLatexDocument(codeText) {
  return /\\(?:documentclass|usepackage|section|subsection|chapter)\b|\\begin\{document\}/.test(String(codeText || ''));
}

export function isLikelyInlineMath(body, openPrevCh = '', closeNextCh = '') {
  if (!body || body.includes('\n')) return false;
  if (/^\s|\s$/.test(body)) return false;
  if (openPrevCh && /[A-Za-z0-9\\]/.test(openPrevCh)) return false;
  if (closeNextCh && /[A-Za-z0-9_]/.test(closeNextCh)) return false;
  if (body.startsWith('(') && isLikelyShellExpr(body.slice(1))) return false;
  if (ENV_PATH_BODY_RE.test(body)) return false;
  return true;
}

function findInlineCodeSpanEnd(s, start) {
  let tickLen = 0;
  const n = s.length;
  while (start + tickLen < n && s.charCodeAt(start + tickLen) === 96) tickLen++;
  let pos = start + tickLen;
  while (pos < n) {
    if (s.charCodeAt(pos) === 10) return -1;
    if (s.charCodeAt(pos) === 96) {
      let run = 0;
      while (pos + run < n && s.charCodeAt(pos + run) === 96) run++;
      if (run === tickLen) return pos + run;
      pos += run;
      continue;
    }
    pos++;
  }
  return -1;
}

function isEscaped(s, idx) {
  let bs = 0;
  for (let p = idx - 1; p >= 0 && s.charCodeAt(p) === 92; p--) bs++;
  return (bs & 1) === 1;
}

function findClosingInlineDollar(s, openIdx) {
  const n = s.length;
  for (let i = openIdx + 1; i < n; i++) {
    const code = s.charCodeAt(i);
    if (code === 10) return -1;
    if (code === 36 && !isEscaped(s, i)) {
      if (i + 1 < n && s.charCodeAt(i + 1) === 36) return -1;
      return i;
    }
  }
  return -1;
}

function findClosingDoubleDollar(s, openIdx) {
  const n = s.length;
  for (let i = openIdx + 2; i < n - 1; i++) {
    const code = s.charCodeAt(i);
    if (code === 10) return -1;
    if (code === 36 && s.charCodeAt(i + 1) === 36 && !isEscaped(s, i)) return i;
  }
  return -1;
}

function findClosingLatexParen(s, openIdx) {
  const n = s.length;
  for (let i = openIdx + 2; i < n - 1; i++) {
    const code = s.charCodeAt(i);
    if (code === 10) return -1;
    if (code === 92 && s.charCodeAt(i + 1) === 41 && !isEscaped(s, i)) return i;
  }
  return -1;
}

/**
 * Scan inline Markdown text, keeping inline backtick spans untouched and replacing valid
 * `$...$`, `$$...$$`, and `\(...\)` expressions with sentinel tokens for `expandMathText`.
 */
export function tokenizeInlineMath(raw) {
  const s = String(raw ?? '');
  if (!s || (!s.includes('$') && !s.includes('\\'))) {
    return { text: s, slots: null };
  }
  const n = s.length;
  const slots = [];
  let out = '';
  let changed = false;
  let i = 0;

  while (i < n) {
    const code = s.charCodeAt(i);

    // Preserve inline code spans verbatim without scanning math inside them.
    if (code === 96) {
      const end = findInlineCodeSpanEnd(s, i);
      if (end > i) {
        out += s.slice(i, end);
        i = end;
        continue;
      }
    }

    // Escaped dollar `\$` -> literal `$` (sentinel so unescaped-dollar scanner ignores it).
    if (code === 92 && i + 1 < n) {
      const nextCode = s.charCodeAt(i + 1);
      if (nextCode === 36 && !isEscaped(s, i)) {
        out += MATH_ESC_DOLLAR;
        changed = true;
        i += 2;
        continue;
      }
      // Inline `\(...\)` math.
      if (nextCode === 40 && !isEscaped(s, i)) {
        const closeIdx = findClosingLatexParen(s, i);
        if (closeIdx > i + 2) {
          const body = s.slice(i + 2, closeIdx);
          if (body.trim() && !isLikelyShellExpr(body)) {
            const idx = slots.length;
            slots.push({ tex: body.trim(), display: false });
            out += `${MATH_SLOT_PREFIX}${idx}${MATH_SLOT_SUFFIX}`;
            changed = true;
            i = closeIdx + 2;
            continue;
          }
        }
      }
    }

    // Inline `$$...$$` or `$...$`.
    if (code === 36 && !isEscaped(s, i)) {
      if (i + 1 < n && s.charCodeAt(i + 1) === 36) {
        const closeIdx = findClosingDoubleDollar(s, i);
        if (closeIdx > i + 2) {
          const body = s.slice(i + 2, closeIdx).trim();
          if (body) {
            const idx = slots.length;
            slots.push({ tex: body, display: true });
            out += `${MATH_SLOT_PREFIX}${idx}${MATH_SLOT_SUFFIX}`;
            changed = true;
            i = closeIdx + 2;
            continue;
          }
        }
        out += '$$';
        i += 2;
        continue;
      }

      const closeIdx = findClosingInlineDollar(s, i);
      if (closeIdx > i + 1) {
        const body = s.slice(i + 1, closeIdx);
        const openPrevCh = i > 0 ? s[i - 1] : '';
        const closeNextCh = closeIdx + 1 < n ? s[closeIdx + 1] : '';
        if (isLikelyInlineMath(body, openPrevCh, closeNextCh)) {
          const idx = slots.length;
          slots.push({ tex: body, display: false });
          out += `${MATH_SLOT_PREFIX}${idx}${MATH_SLOT_SUFFIX}`;
          changed = true;
          i = closeIdx + 1;
          continue;
        }
      }
    }

    out += s[i];
    i++;
  }

  return changed ? { text: out, slots } : { text: s, slots: null };
}

/**
 * Expand sentinel tokens back into rendered math DOM nodes and literal `$` characters.
 */
export function expandMathText(chunk, slots) {
  const s = String(chunk ?? '');
  if (!s) return [];
  if (!slots?.length && !s.includes(MATH_ESC_DOLLAR)) return [s];

  const out = [];
  let pos = 0;
  while (pos < s.length) {
    const nextStart = s.indexOf('\uE000', pos);
    if (nextStart < 0) {
      out.push(s.slice(pos));
      break;
    }
    if (nextStart > pos) out.push(s.slice(pos, nextStart));
    if (s.startsWith(MATH_ESC_DOLLAR, nextStart)) {
      out.push('$');
      pos = nextStart + MATH_ESC_DOLLAR.length;
      continue;
    }
    const endMarker = s.indexOf(MATH_SLOT_SUFFIX, nextStart);
    if (endMarker > nextStart + MATH_SLOT_PREFIX.length && s.startsWith(MATH_SLOT_PREFIX, nextStart)) {
      const idx = Number(s.slice(nextStart + MATH_SLOT_PREFIX.length, endMarker));
      const slot = Number.isInteger(idx) ? slots?.[idx] : null;
      if (slot) {
        out.push(renderMathNode(slot.tex, slot.display));
        pos = endMarker + MATH_SLOT_SUFFIX.length;
        continue;
      }
    }
    out.push('\uE000');
    pos = nextStart + 1;
  }
  return out;
}
