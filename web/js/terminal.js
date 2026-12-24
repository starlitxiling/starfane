// starfane web console — ANSI stripping, Nerd Font detection + PUA compatibility fallback,
// chunked virtualized terminal rendering, and terminal-to-Markdown turn parsing.
import { GLYPH_MODE_KEY, TERM_CHUNK_LINES, TERM_WRAP_KEY } from './constants.js';
import { h } from './dom.js';
import { L } from './i18n.js';
import { parseUnicodeQrMatrix, renderQrCodeBlock } from './markdown.js';
import { APP, S, UI, clampWindowZoom, hashStr } from './store.js';

const BASE_XTERM_FONT_SIZE = 13;
const mountedXtermInstances = new Set();

export function registerXtermInstance(inst) {
  if (!inst || !inst.term) return () => {};
  const entry = {
    term: inst.term,
    fitAddon: inst.fitAddon || null,
    baseFontSize: Number(inst.baseFontSize) > 0 ? Number(inst.baseFontSize) : BASE_XTERM_FONT_SIZE,
  };
  mountedXtermInstances.add(entry);
  syncTerminalZoom(S.windowZoom);
  return () => { mountedXtermInstances.delete(entry); };
}

export function syncTerminalZoom(zoomPct = S.windowZoom) {
  cachedCharWidth = null;
  const cleanZoom = clampWindowZoom(zoomPct);
  const factor = cleanZoom / 100;
  for (const inst of mountedXtermInstances) {
    try {
      if (inst.term?.options) {
        inst.term.options.fontSize = Math.max(10, Math.round(inst.baseFontSize * factor));
      }
      inst.fitAddon?.fit?.();
    } catch { /* ignore detached xterm fit errors */ }
  }
  return { zoomPct: cleanZoom, zoomFactor: factor, xtermCount: mountedXtermInstances.size };
}

let cachedNerdSupport = null;
let cachedCharWidth = null;
let userFontProbed = false;
let userFontLoaded = false;
let fontsReadyBound = false;

function formatFontFamilyToken(raw) {
  const clean = String(raw || '').trim();
  if (!clean) return '';
  return clean.includes(',') || clean.startsWith('"') || clean.startsWith("'") ? clean : `"${clean}"`;
}

function syncTermMonoCss() {
  const parts = [];
  const configured = formatFontFamilyToken(S.terminalFont);
  if (configured) parts.push(configured);
  if (userFontLoaded) parts.push('"StarfaneUserTermFont"');
  parts.push('var(--term-mono-base)');
  document.documentElement.style.setProperty('--term-mono', parts.join(', '));
}

let fontsReprobeTimer = 0;
function bindFontsReadyReprobe() {
  if (fontsReadyBound || typeof document === 'undefined' || !document.fonts) return;
  fontsReadyBound = true;
  const runProbe = () => {
    const prev = cachedNerdSupport;
    cachedNerdSupport = null;
    cachedCharWidth = null;
    if (prev !== null && detectNerdFontSupport(true) !== prev) {
      APP.schedule();
    }
  };
  const scheduleReprobe = (ev) => {
    const faces = ev?.fontfaces;
    if (
      Array.isArray(faces)
      && faces.length > 0
      && faces.every((f) => String(f?.family || '').replace(/["']/g, '').startsWith('KaTeX_'))
    ) {
      return;
    }
    if (fontsReprobeTimer) clearTimeout(fontsReprobeTimer);
    fontsReprobeTimer = setTimeout(() => {
      fontsReprobeTimer = 0;
      runProbe();
    }, 150);
  };
  document.fonts.ready.then(runProbe).catch(() => {});
  if (typeof document.fonts.addEventListener === 'function') {
    document.fonts.addEventListener('loadingdone', scheduleReprobe);
  }
}

const ANSI_OSC_RE = /\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g;
const ANSI_CSI_RE = /\x1b\[[0-9;?]*[ -/]*[@-~]/g;
const ANSI_ESC_RE = /\x1b[@-Z\\-_]/g;

export function stripAnsi(raw) {
  let s = String(raw || '');
  if (!s) return '';
  if (s.includes('\x1b')) {
    s = s.replace(ANSI_OSC_RE, '').replace(ANSI_CSI_RE, '').replace(ANSI_ESC_RE, '');
  }
  if (s.includes('\r')) s = s.replace(/\r\n?/g, '\n');
  if (s.includes('\u00a0')) s = s.replace(/\u00a0/g, ' ');
  return s;
}

/**
 * Load optional user custom font (`~/.config/starfane/fonts/terminal.woff2`, only when reported
 * present by daemon state so DevTools sees zero 404s) and/or configured `web.terminal_font` family,
 * then re-probe Nerd Font glyph coverage.
 */
export function applyTerminalFontConfig(fontFamily, hasUserFont = false) {
  const clean = String(fontFamily || '').trim();
  if (clean && S.terminalFont !== clean) {
    S.terminalFont = clean;
    syncTermMonoCss();
    cachedNerdSupport = null;
    cachedCharWidth = null;
  }
  if (hasUserFont && !userFontProbed && typeof FontFace !== 'undefined') {
    userFontProbed = true;
    const face = new FontFace('StarfaneUserTermFont', 'url(/assets/user-term-font.woff2)');
    face.load()
      .then((loaded) => {
        document.fonts.add(loaded);
        userFontLoaded = true;
        syncTermMonoCss();
        cachedNerdSupport = null;
        cachedCharWidth = null;
        APP.schedule();
      })
      .catch(() => { /* optional user font failed to decode */ });
  }
}

export function measureTermCharWidth() {
  if (cachedCharWidth !== null) return cachedCharWidth;
  try {
    const stack = resolveComputedTermFont();
    const canvas = document.createElement('canvas');
    const ctx = canvas.getContext('2d', { willReadFrequently: true });
    if (ctx) {
      ctx.font = `13px ${stack}`;
      const w = ctx.measureText('00000000000000000000').width / 20;
      if (Number.isFinite(w) && w >= 5 && w <= 14) {
        cachedCharWidth = w;
        return w;
      }
    }
  } catch { /* fallback */ }
  cachedCharWidth = 7.8;
  return cachedCharWidth;
}

export function estimateTerminalCols(text, reportedCols = null) {
  if (Number.isFinite(reportedCols) && reportedCols >= 40) {
    return Math.min(200, Math.round(reportedCols));
  }
  const lines = String(text || '').split('\n');
  const tail = lines.slice(Math.max(0, lines.length - 40));
  let maxCols = 80;
  for (const line of tail) {
    let cols = 0;
    for (const ch of line) {
      const cp = ch.codePointAt(0) || 0;
      cols += (cp >= 0x1100 && (
        cp <= 0x115f || cp === 0x2329 || cp === 0x232a
        || (cp >= 0x2e80 && cp <= 0xa4cf && cp !== 0x303f)
        || (cp >= 0xac00 && cp <= 0xd7a3)
        || (cp >= 0xf900 && cp <= 0xfaff)
        || (cp >= 0xfe10 && cp <= 0xfe19)
        || (cp >= 0xfe30 && cp <= 0xfe6f)
        || (cp >= 0xff00 && cp <= 0xff60)
        || (cp >= 0xffe0 && cp <= 0xffe6)
        || cp >= 0x1f300
      )) ? 2 : 1;
    }
    if (cols > maxCols) maxCols = cols;
  }
  return Math.max(80, Math.min(160, maxCols));
}

function resolveComputedTermFont() {
  if (!document.body) return 'monospace';
  const probe = document.createElement('span');
  probe.style.cssText = 'position:fixed;left:-9999px;visibility:hidden;pointer-events:none;font-family:var(--term-mono)';
  document.body.appendChild(probe);
  const stack = getComputedStyle(probe).fontFamily || 'monospace';
  probe.remove();
  return stack;
}

/**
 * Offscreen <canvas> differential pixel probe comparing Nerd Font PUA glyphs rendered under the
 * resolved `--term-mono` stack against BOTH unassigned `.notdef` tofu probes (`\uEFFF`, `\uF8FE`)
 * AND plain system monospace (`ui-monospace, Menlo, Consolas, monospace`).
 * Eliminates macOS LastResort / fallback false positives.
 */
export function detectNerdFontSupport(force = false) {
  bindFontsReadyReprobe();
  if (cachedNerdSupport !== null && !force) return cachedNerdSupport;
  try {
    const canvas = document.createElement('canvas');
    canvas.width = 40;
    canvas.height = 40;
    const ctx = canvas.getContext('2d', { willReadFrequently: true });
    if (!ctx) {
      cachedNerdSupport = false;
      return false;
    }
    const fontStack = resolveComputedTermFont();
    const baselineStack = 'ui-monospace, "SF Mono", Menlo, Consolas, monospace';
    const renderBytes = (ch, stack) => {
      ctx.clearRect(0, 0, 40, 40);
      ctx.fillStyle = '#000';
      ctx.textBaseline = 'top';
      ctx.font = `24px ${stack}`;
      ctx.fillText(ch, 4, 4);
      const data = ctx.getImageData(0, 0, 40, 40).data;
      let nonZero = 0;
      const sig = [];
      for (let i = 3; i < data.length; i += 16) {
        const a = data[i];
        if (a > 20) nonZero++;
        sig.push(a > 60 ? 1 : 0);
      }
      return { nonZero, key: sig.join('') };
    };
    const notdefE = renderBytes('\uEFFF', fontStack);
    const notdefF = renderBytes('\uF8FE', fontStack);
    const probes = ['\uE0B0', '\uF179', '\uF07C', '\uF017'];
    let matched = 0;
    for (const g of probes) {
      const r = renderBytes(g, fontStack);
      const base = renderBytes(g, baselineStack);
      if (
        r.nonZero > 4
        && r.key !== notdefE.key
        && r.key !== notdefF.key
        && r.key !== base.key
      ) {
        matched++;
      }
    }
    cachedNerdSupport = matched >= 3;
    return cachedNerdSupport;
  } catch {
    cachedNerdSupport = false;
    return false;
  }
}

export function effectiveGlyphMode() {
  if (UI.termGlyphMode === 'raw') return 'raw';
  if (UI.termGlyphMode === 'compat') return 'compat';
  return detectNerdFontSupport() ? 'raw' : 'compat';
}

export function cycleGlyphMode() {
  const eff = effectiveGlyphMode();
  const next = eff === 'compat' ? 'raw' : 'compat';
  UI.termGlyphMode = next;
  try {
    localStorage.setItem(GLYPH_MODE_KEY, next);
  } catch { /* ignore */ }
  APP.rerender();
}

export function toggleTermWrap() {
  UI.termWrap = !UI.termWrap;
  try {
    localStorage.setItem(TERM_WRAP_KEY, UI.termWrap ? '1' : '0');
  } catch { /* ignore */ }
  APP.rerender();
}

// Comprehensive Powerlevel10k / Starship / Oh-My-Zsh / Powerline / Nerd Font PUA -> Unicode map.
const PUA_GLYPH_MAP = new Map([
  // Powerline separators (strip/space so prompt pills read cleanly without tofu boxes)
  [0xE0B0, ' '], [0xE0B1, '›'], [0xE0B2, ' '], [0xE0B3, '‹'],
  [0xE0B4, ''], [0xE0B5, ''], [0xE0B6, ''], [0xE0B7, ''],
  [0xE0B8, ' '], [0xE0B9, '/'], [0xE0BA, ' '], [0xE0BB, '/'],
  [0xE0BC, ' '], [0xE0BD, '/'], [0xE0BE, ' '], [0xE0BF, '/'],
  [0xE0C0, ' '], [0xE0C2, ' '], [0xE0C4, ' '], [0xE0C6, ' '],
  // Git & VCS (Powerlevel10k / Starship / Devicons / Octicons / Material Design)
  [0xE0A0, '⎇'], [0xE0A1, 'L'], [0xE0A2, '🔒'], [0xE0A3, 'C'],
  [0xE725, '⎇'], [0xF126, '⎇'], [0xF418, '⎇'], [0xF062C, '⎇'],
  [0xE702, 'git'], [0xE709, 'git'], [0xF09B, 'git'], [0xF113, 'git'],
  [0xF408, 'git'], [0xF1D3, 'git'], [0xF417, 'git'], [0xF02A2, 'git'],
  [0xF296, 'gitlab'], [0xF171, 'bb'],
  [0xE727, '⑂'], [0xE729, '@'], [0xF02B, '#'], [0xF01C, '⚑'],
  [0xF407, '●'], [0xF444, '●'],
  // OS / Host icons (macOS Apple, Linux, Ubuntu, Arch, Debian, Windows, Terminal)
  [0xF179, '⌘'], [0xF302, '⌘'], [0xE711, '⌘'],
  [0xF17C, '🐧'], [0xF31A, '🐧'], [0xF31B, '🐧'], [0xF303, '🐧'], [0xF306, '🐧'], [0xF30A, '🐧'],
  [0xF17A, '⊞'], [0xE70F, '⊞'],
  [0xF120, '›'], [0xF489, '›'], [0xEA85, '›'],
  // Folders & Home & Files
  [0xF07B, '📁'], [0xF07C, '📂'], [0xF114, '📁'], [0xF115, '📂'], [0xF413, '📁'], [0xEA83, '📁'],
  [0xF024B, '📁'], [0xF0256, '📂'],
  [0xF015, '⌂'], [0xF46D, '⌂'], [0xF02DC, '⌂'],
  [0xF15B, '📄'], [0xF4A5, '📄'],
  // Clock / Time / Duration
  [0xF017, '◷'], [0xF64F, '◷'], [0xF43A, '◷'], [0xE383, '◷'], [0xF0954, '◷'], [0xF0150, '◷'],
  [0xF251, '⏳'], [0xF252, '⏳'], [0xF254, '⏳'], [0xF0E4, '⏱'],
  // Check / Error / Warning / Info / Bolt / Lock / Key / User / Gear
  [0xF00C, '✓'], [0xF058, '✓'], [0xF42E, '✓'], [0xF012C, '✓'],
  [0xF00D, '✕'], [0xF057, '✕'], [0xF467, '✕'], [0xF0156, '✕'],
  [0xF071, '⚠'], [0xF06A, '⚠'], [0xF421, '⚠'], [0xEA6C, '⚠'], [0xF12A, '!'],
  [0xF0E7, '⚡'], [0xF49B, '⚡'],
  [0xF023, '🔒'], [0xF456, '🔒'], [0xF084, '🔑'],
  [0xF007, '👤'], [0xF415, '👤'],
  [0xF013, '⚙'], [0xF085, '⚙'], [0xF2DB, '⚙'], [0xF002, '🔍'],
  [0xF0EB, '💡'], [0xF0A0, '💾'], [0xF135, '🚀'], [0xF011, '⏻'], [0xF240, '🔋'],
  // Runtimes / Languages / Tools
  [0xE73C, 'py'], [0xE235, 'py'], [0xE606, 'py'], [0xF0320, 'py'],
  [0xE7A8, 'rs'], [0xF1617, 'rs'],
  [0xE718, 'node'], [0xED0D, 'node'], [0xE781, 'js'],
  [0xE627, 'go'], [0xE626, 'go'],
  [0xF308, 'docker'], [0xE7B0, 'docker'],
  [0xF487, 'pkg'], [0xE71E, 'npm'], [0xF1B3, 'box'],
  [0xE77F, 'c#'], [0xE61E, 'c'], [0xE61D, 'c++'], [0xE738, 'java'],
  [0xE791, 'rb'], [0xF0C2, '☁'], [0xE7AA, '☁'],
  // Arrows / Prompts / Bullets
  [0xF061, '→'], [0xF054, '›'], [0xF105, '›'], [0xF101, '»'],
  [0xF0DA, '▸'], [0xF0D7, '▾'], [0xF111, '●'],
]);

const PUA_TEST_RE = /[\uE000-\uF8FF]|[\u{F0000}-\u{FFFFD}]|[\u{100000}-\u{10FFFD}]/u;
const PUA_EXEC_RE = /[\uE000-\uF8FF]|[\u{F0000}-\u{FFFFD}]|[\u{100000}-\u{10FFFD}]/gu;

/**
 * Replace Nerd Font / Powerline Private Use Area code points with crisp universal Unicode
 * equivalents so prompts never render as ugly tofu boxes when Nerd Fonts are unavailable.
 */
export function normalizeTerminalGlyphs(text) {
  const s = String(text || '');
  if (!s || !PUA_TEST_RE.test(s)) return s;
  const parts = [];
  let last = 0;
  let lastChar = '';
  PUA_EXEC_RE.lastIndex = 0;
  let m;
  while ((m = PUA_EXEC_RE.exec(s)) !== null) {
    if (m.index > last) {
      const seg = s.slice(last, m.index);
      parts.push(seg);
      lastChar = seg[seg.length - 1];
    }
    const ch = m[0];
    const cp = ch.codePointAt(0);
    const mapped = PUA_GLYPH_MAP.get(cp);
    if (mapped !== undefined) {
      if (mapped) {
        parts.push(mapped);
        lastChar = mapped[mapped.length - 1];
      }
    } else if (lastChar && !/\s/.test(lastChar)) {
      // Unmapped Nerd Font PUA glyph -> drop cleanly rather than displaying a missing-glyph tofu box.
      parts.push(' ');
      lastChar = ' ';
    }
    last = PUA_EXEC_RE.lastIndex;
  }
  if (last < s.length) parts.push(s.slice(last));
  return parts.join('');
}

export function formatTerminalText(raw) {
  const clean = stripAnsi(raw);
  return effectiveGlyphMode() === 'compat' ? normalizeTerminalGlyphs(clean) : clean;
}

/**
 * Render terminal text into 200-line `<pre class="term-pre term-chunk">` blocks styled with
 * `content-visibility: auto`, allowing 50,000+ scrollback lines to render smoothly without DOM jank.
 */
function appendTextChunks(out, lines, chunkClass) {
  if (!lines.length) return;
  for (let i = 0; i < lines.length; i += TERM_CHUNK_LINES) {
    const slice = lines.slice(i, i + TERM_CHUNK_LINES).join('\n');
    out.push(h('pre', { class: chunkClass }, slice));
  }
}

function buildRawTerminalSegments(text) {
  const str = String(text || '');
  const lines = str.split('\n');
  const hasBlockQr = /[▄▀]/.test(str) || /█{16}/.test(str);
  const segs = [];
  if (!hasBlockQr) {
    for (let i = 0; i < lines.length; i += TERM_CHUNK_LINES) {
      const slice = lines.slice(i, i + TERM_CHUNK_LINES).join('\n');
      segs.push({ type: 'text', key: hashStr(slice), text: slice });
    }
    return segs;
  }

  const textBuf = [];
  const flushText = () => {
    if (!textBuf.length) return;
    for (let i = 0; i < textBuf.length; i += TERM_CHUNK_LINES) {
      const slice = textBuf.slice(i, i + TERM_CHUNK_LINES).join('\n');
      segs.push({ type: 'text', key: hashStr(slice), text: slice });
    }
    textBuf.length = 0;
  };
  let i = 0;
  while (i < lines.length) {
    if (/^[█▀▄ \u00a0]+$/.test(lines[i]) && /[█▀▄]/.test(lines[i])) {
      let j = i;
      while (j < lines.length && /^[█▀▄ \u00a0]+$/.test(lines[j])) {
        if (!lines[j].trim() && j > i) break;
        j++;
      }
      const blockText = lines.slice(i, j).join('\n');
      if (j - i >= 10 && parseUnicodeQrMatrix(blockText)) {
        flushText();
        segs.push({ type: 'qr', key: `qr:${hashStr(blockText)}`, text: blockText });
        i = j;
        continue;
      }
    }
    textBuf.push(lines[i]);
    i++;
  }
  flushText();
  if (!segs.length) segs.push({ type: 'text', key: hashStr(''), text: '' });
  return segs;
}

function createRawSegmentNode(seg) {
  if (seg.type === 'qr') {
    const qr = renderQrCodeBlock(seg.text, 'qr');
    if (qr) {
      qr.classList.add('term-qr-wrap');
      return qr;
    }
  }
  return h('pre', { class: 'term-pre term-chunk' }, seg.text);
}

/**
 * Create a persistent raw terminal shell that updates 200-line `.term-chunk` blocks in place.
 */
export function createRawTerminalView() {
  const container = h('div', { class: 'term-chunks' });
  return {
    root: h('div', { class: 'term-scroll' }, container),
    container,
    items: [],
  };
}

/**
 * Reconcile raw terminal text against an existing `RawTerminalView`, keeping unchanged `<pre>`
 * chunk nodes untouched and updating appended/tail `<pre>.textContent` in place.
 */
export function patchRawTerminalView(rv, text) {
  if (!rv) return;
  const segments = buildRawTerminalSegments(text);
  const existingLen = rv.items.length;
  const sharedLen = Math.min(existingLen, segments.length);

  for (let i = 0; i < sharedLen; i++) {
    const item = rv.items[i];
    const seg = segments[i];
    if (item.type === seg.type && item.key === seg.key) continue;
    if (item.type === 'text' && seg.type === 'text') {
      item.el.textContent = seg.text;
      item.key = seg.key;
      continue;
    }
    const nextEl = createRawSegmentNode(seg);
    item.el.replaceWith(nextEl);
    rv.items[i] = { type: seg.type, key: seg.key, el: nextEl };
  }

  if (segments.length > existingLen) {
    const frag = document.createDocumentFragment();
    for (let i = existingLen; i < segments.length; i++) {
      const seg = segments[i];
      const nextEl = createRawSegmentNode(seg);
      frag.appendChild(nextEl);
      rv.items.push({ type: seg.type, key: seg.key, el: nextEl });
    }
    rv.container.appendChild(frag);
  } else if (existingLen > segments.length) {
    for (let i = segments.length; i < existingLen; i++) {
      rv.items[i].el.remove();
    }
    rv.items.length = segments.length;
  }
}

export function renderChunkedTerminal(text) {
  const str = String(text || '');
  const lines = str.split('\n');
  const hasBlockQr = /[▄▀]/.test(str) || /█{16}/.test(str);
  if (!hasBlockQr) {
    if (lines.length <= TERM_CHUNK_LINES + 50) {
      return h('div', { class: 'term-scroll' }, h('pre', { class: 'term-pre' }, str));
    }
    const chunks = [];
    appendTextChunks(chunks, lines, 'term-pre term-chunk');
    return h('div', { class: 'term-scroll' }, h('div', { class: 'term-chunks' }, chunks));
  }

  const out = [];
  const textBuf = [];
  const chunkClass = lines.length > TERM_CHUNK_LINES + 50 ? 'term-pre term-chunk' : 'term-pre';
  let i = 0;
  while (i < lines.length) {
    if (/^[█▀▄ \u00a0]+$/.test(lines[i]) && /[█▀▄]/.test(lines[i])) {
      let j = i;
      while (j < lines.length && /^[█▀▄ \u00a0]+$/.test(lines[j])) {
        if (!lines[j].trim() && j > i) break;
        j++;
      }
      const blockText = lines.slice(i, j).join('\n');
      const qr = j - i >= 10 && parseUnicodeQrMatrix(blockText) ? renderQrCodeBlock(blockText, 'qr') : null;
      if (qr) {
        appendTextChunks(out, textBuf.splice(0), chunkClass);
        qr.classList.add('term-qr-wrap');
        out.push(qr);
        i = j;
        continue;
      }
    }
    textBuf.push(lines[i]);
    i++;
  }
  appendTextChunks(out, textBuf, chunkClass);
  const inner = out.length === 1 && out[0].tagName === 'PRE'
    ? out[0]
    : h('div', { class: 'term-chunks' }, out);
  return h('div', { class: 'term-scroll' }, inner);
}

const PURE_BOX_RE = /^\s*[─━═_╭╮╰╯┌┐└┘├┤┬┴┼│\s]{4,}\s*$/;
const TUI_CHROME_RE = /(?:^\s*\?\s*for shortcuts\b|shift\+tab to cycle|esc to interrupt|alt\+s\b|context left\b|←\s*(?:\d+\s+)?agents?\b|←\s*for agents\b|^\s*›\s*Ask Codex to do anything\s*$|^\s*⏵⏵\s*auto mode\b|^\s*●\s*\[\d{2}:\d{2}:\d{2}\]\s*cron\b|^\s*(?:Opus|Sonnet|Haiku|Claude|GPT-[^\s|]+)\s+[^|\n]*(?:\|\s*~\/|·\s*~\/))/i;
const EMPTY_PROMPT_RE = /^\s*[❯›>]\s*$/;
const WORKED_FOR_RE = /^\s*(?:Worked for\s+\S+\s*[•·]|[✻✳✶✢·*]\s+[A-Z][a-z]+\s+for\s+\d)/i;

// Interactive TUI menu cursor detection (prevents Claude/Codex/AGY approval & picker menus
// from being misparsed as fake `你 #N` user bubbles in Reading view).
const TUI_MENU_OPTION_RE = /^(?:\d+\.\s+)?(?:continue without using th(?:is|ese) mcp\b|use th(?:is|ese) mcp servers?\b|use th(?:is|ese) and all future\b|yes,\s*i trust this (?:folder|workspace|project|directory)\b|yes,\s*run command\b|yes,\s*and always allow\b|yes,\s*and allow\b|yes,\s*proceed\b|yes,\s*continue\b|yes,\s*don'?t ask again\b|yes,\s*allow\b|no,\s*exit\b|no,\s*cancel\b|no,\s*skip\b|no,\s*and tell\b|trust and continue\b|back to agent command center\b|allow once\b|allow always\b|allow for this session\b|always allow\b|update now\b|skip until next version\b)/i;
const TUI_MENU_HEADER_RE = /(?:new mcp servers? found\b|mcp servers? may execute code|trust this (?:folder|workspace|project|directory)|do you trust the (?:files|contents) (?:in|of) this|is this a project you created or one you trust|quick safety check|folder access\b|update available\b|run this command\?|requesting permission for:|do you want to (?:proceed|continue|run|allow|make this edit|create|delete|overwrite)|would you like to (?:proceed|continue|allow)|select an option\b|choose an option\b|accessing workspace:)/i;
const TUI_MENU_FOOTER_RE = /(?:enter to confirm|esc to cancel|enter(?: to)? continue|esc(?: to)? (?:skip|back|cancel)|↑\/↓\s*(?:to\s*)?navigate|up\/down\s*(?:to\s*)?navigate|press enter\b|space to (?:select|toggle)|tab\s+(?:to\s+)?amend|ctrl\+g\s+edit\/expand)/i;
const TUI_MENU_BOUNDARY_RE = /^\s*(?:⏺|❯\s+\S|›\s+\S)/;
const TUI_PEER_EXCLUDE_RE = /^\s*(?:[•●▪⏺⎿❯›>#\-*]|```)/;

function unboxLine(line) {
  const s = String(line || '');
  const m = s.match(/^\s*│\s?(.*?)\s?│\s*$/);
  return m ? m[1] : s;
}

export function isTuiMenuSelectionLine(lines, idx, rawOptionText = null) {
  if (!Array.isArray(lines) || idx < 0 || idx >= lines.length) return false;
  const rawLine = unboxLine(lines[idx]);
  const cursorMatch = rawLine.match(/^(\s*)[❯›>]\s+(.+)$/);
  const opt = String(rawOptionText ?? cursorMatch?.[2] ?? '').trim();
  if (!opt) return false;

  // 1. Direct known TUI menu option text.
  if (TUI_MENU_OPTION_RE.test(opt)) return true;

  // 2. Scan up (<= 6 lines) for a TUI menu header, stopping at prior turn / footer boundaries.
  const minUp = Math.max(0, idx - 6);
  for (let j = idx - 1; j >= minUp; j--) {
    const u = unboxLine(lines[j]).trim();
    if (!u || PURE_BOX_RE.test(u)) continue;
    if (TUI_MENU_FOOTER_RE.test(u) || TUI_MENU_BOUNDARY_RE.test(u) || WORKED_FOR_RE.test(u)) break;
    if (TUI_MENU_HEADER_RE.test(u)) {
      // Guard conversational "Do you want to proceed ..." followed by a long prose user reply.
      if (/(?:do you want to|would you like to)/i.test(u) && opt.length > 120) continue;
      return true;
    }
  }

  // 3. Scan down (<= 6 lines) for a TUI menu footer, stopping at next turn / assistant marker.
  const maxDown = Math.min(lines.length - 1, idx + 6);
  for (let j = idx + 1; j <= maxDown; j++) {
    const u = unboxLine(lines[j]).trim();
    if (!u || PURE_BOX_RE.test(u)) continue;
    if (TUI_MENU_BOUNDARY_RE.test(u) || WORKED_FOR_RE.test(u)) break;
    if (TUI_MENU_FOOTER_RE.test(u)) return true;
  }

  // 4. Adjacent numbered options (e.g. `› 1. ...` with `  2. ...` below, or `❯ 2. ...` with `  1. ...` above).
  const numMatch = opt.match(/^(\d+)\.\s+\S+/);
  if (numMatch) {
    const n = Number(numMatch[1]);
    if (n >= 1 && n <= 9) {
      for (const dir of [-1, 1]) {
        for (let step = 1; step <= 3; step++) {
          const j = idx + dir * step;
          if (j < 0 || j >= lines.length) break;
          const u = unboxLine(lines[j]).trim();
          if (!u || PURE_BOX_RE.test(u)) continue;
          if (TUI_MENU_BOUNDARY_RE.test(u) || WORKED_FOR_RE.test(u)) break;
          const peerNum = u.match(/^(\d+)\.\s+\S+/);
          if (peerNum) {
            const pn = Number(peerNum[1]);
            if (pn === n + dir || pn === n - 1 || pn === n + 1) return true;
          }
        }
      }
    }
  }

  // 5. Indented peer option line directly adjacent (idx - 1 or idx + 1), guarded against wrapped user prose.
  if (cursorMatch && opt.length <= 65 && !/[.!?。！？]$/.test(opt)) {
    const cursorIndent = cursorMatch[1].length;
    const isPeerOption = (j, below) => {
      if (j < 0 || j >= lines.length) return false;
      const rawPeer = unboxLine(lines[j]);
      const peerTrim = rawPeer.trim();
      if (!peerTrim || peerTrim.length < 2 || peerTrim.length > 72) return false;
      if (PURE_BOX_RE.test(peerTrim) || TUI_CHROME_RE.test(peerTrim) || WORKED_FOR_RE.test(peerTrim)) return false;
      if (TUI_PEER_EXCLUDE_RE.test(rawPeer)) return false;
      if (/[.!?。！？:：]$/.test(peerTrim)) return false;
      const peerIndent = rawPeer.match(/^(\s*)/)[1].length;
      const aligned = peerIndent === cursorIndent + 2 || (cursorIndent >= 1 && peerIndent === cursorIndent);
      if (!aligned) return false;
      if (below && cursorIndent === 0 && (opt.length > 50 || !/^[A-Z0-9\u4e00-\u9fff]/.test(peerTrim))) return false;
      return true;
    };
    if (isPeerOption(idx - 1, false) || isPeerOption(idx + 1, true)) return true;
  }

  return false;
}

/**
 * Extract a concise, ANSI-clean menu snippet from cached terminal output for the interactive
 * approval card (`renderInteractivePromptBar`), preserving relative option alignment.
 */
export function extractInteractiveMenuSnippet(rawText, maxLines = 6) {
  if (!rawText) return '';
  const cleaned = formatTerminalText(rawText);
  const rawLines = cleaned.split('\n');
  const kept = [];
  for (let i = 0; i < rawLines.length; i++) {
    const u = unboxLine(rawLines[i]).replace(/\s+$/, '');
    const t = u.trim();
    if (!t || PURE_BOX_RE.test(t) || EMPTY_PROMPT_RE.test(t) || TUI_CHROME_RE.test(t) || WORKED_FOR_RE.test(t)) {
      continue;
    }
    kept.push(u);
  }
  if (!kept.length) return '';
  const tail = kept.slice(-12);
  let cursorPos = -1;
  for (let i = tail.length - 1; i >= 0; i--) {
    if (/^\s*[❯›>]\s+\S+/.test(tail[i])) {
      cursorPos = i;
      break;
    }
  }
  let slice;
  if (cursorPos >= 0) {
    let start = Math.max(0, cursorPos - 3);
    let end = Math.min(tail.length, start + maxLines);
    if (end - start < maxLines) start = Math.max(0, end - maxLines);
    slice = tail.slice(start, end);
  } else {
    slice = tail.slice(-maxLines);
  }
  let minIndent = Infinity;
  for (let i = 0; i < slice.length; i++) {
    const ind = slice[i].match(/^(\s*)/)[1].length;
    if (ind < minIndent) minIndent = ind;
  }
  if (!Number.isFinite(minIndent)) minIndent = 0;
  return slice.map((l) => l.slice(minIndent)).join('\n').trim();
}

const QUESTION_CHAT_CHROME_GUARD_RE = /\?\s*for shortcuts\b|esc to interrupt\b|ctrl\+c to interrupt\b|ask codex to do anything/i;
const STARTUP_MODAL_GUARD_RE = /do you trust the (?:files|contents) (?:in|of) this|trust this (?:folder|workspace|project|directory)|new mcp servers? found\b|update available\s*[·→]|yes,\s*i trust this folder/i;
const WRITEIN_LABEL_RE = /^(?:write-in(?:\.{3}|…)?|type something\.?|type your own answer\b.*|other|custom(?:\.{3}|…)?|none of the above|自定义(?:输入|回答|选项)?)$/i;
const RECOMMENDED_TAG_RE = /\(\s*recommended\s*\)|（\s*推荐\s*）/ig;

function isQuestionFooterLine(trimmedLine) {
  const fl = trimmedLine.toLowerCase();
  const hasNavAction = fl.includes('navigate')
    && ['submit', 'select', 'toggle', 'skip', 'cancel', 'confirm', 'next', 'prev', 'continue', 'switch', 'back', 'amend', 'edit/expand', 'expand', 'ctrl+g']
      .some((kw) => fl.includes(kw));
  const hasAmendOrExpand = (fl.includes('tab amend') || fl.includes('tab to amend') || fl.includes('edit/expand') || fl.includes('ctrl+g'))
    && (fl.includes('esc') || fl.includes('navigate') || fl.includes('↑') || fl.includes('↓'));
  const hasSubmitModifier = [
    'enter to submit', 'enter to select', 'enter to confirm', 'enter to continue',
    'enter submit', 'enter confirm', 'enter continue',
  ].some((kw) => fl.includes(kw)) && [
    'tab', 'esc', 'cancel', 'skip', 'back', 'notes', 'unanswered',
    'navigate', 'select', 'toggle', 'next', 'prev', '↑', '↓', 'up/down',
  ].some((kw) => fl.includes(kw));
  const hasToggle = (fl.includes('space to toggle') || fl.includes('space toggle'))
    && ['enter', 'esc', 'navigate', '↑', '↓', 'cancel', 'submit', 'confirm', 'skip'].some((kw) => fl.includes(kw));
  const hasWriteIn = (fl.includes('enter to submit') || fl.includes('enter submit'))
    && (fl.includes('esc back') || fl.includes('esc to cancel') || fl.includes('esc cancel') || fl.includes('esc to go back'));
  const hasCodexNotes = fl.includes('tab or esc to add notes')
    || fl.includes('enter to submit answer')
    || (fl.includes('unanswered') && fl.includes('enter') && fl.includes('submit'));
  return hasNavAction || hasAmendOrExpand || hasSubmitModifier || hasToggle || hasWriteIn || hasCodexNotes;
}

function isFooterContinuationLine(trimmedLine) {
  const fl = String(trimmedLine || '').toLowerCase();
  return fl.includes('esc to cancel')
    || fl.includes('esc cancel')
    || fl.includes('context left')
    || fl.includes('shift+tab')
    || fl.includes('edit/expand')
    || fl.includes('tab amend')
    || fl.startsWith('auto ·')
    || fl.includes(' · high')
    || fl.includes(' · medium')
    || fl.includes(' · low');
}

function locateMenuFooter(win, optStartRe) {
  const bottomStart = Math.max(0, win.length - 6);
  for (let i = win.length - 1; i >= bottomStart; i--) {
    const distFromEnd = win.length - 1 - i;
    if (distFromEnd >= 4) {
      let allCont = true;
      for (let k = i + 1; k < win.length; k++) {
        if (!isFooterContinuationLine(win[k].trim)) { allCont = false; break; }
      }
      if (!allCont) continue;
    }
    if (optStartRe.test(win[i].raw)) continue;
    if (isQuestionFooterLine(win[i].trim)) {
      const parts = [win[i].trim];
      if (i + 1 < win.length && isFooterContinuationLine(win[i + 1].trim)) {
        parts.push(win[i + 1].trim);
      }
      if (i + 2 < win.length && parts.length === 2 && isFooterContinuationLine(win[i + 2].trim)) {
        parts.push(win[i + 2].trim);
      }
      const footerText = parts.join(' ');
      return { footerIdx: i, footerText, footerLower: footerText.toLowerCase() };
    }
    if (i + 1 < win.length && !optStartRe.test(win[i + 1].raw) && isFooterContinuationLine(win[i + 1].trim)) {
      const parts = [win[i].trim, win[i + 1].trim];
      if (i + 2 < win.length && isFooterContinuationLine(win[i + 2].trim)) {
        parts.push(win[i + 2].trim);
      }
      const combined = parts.join(' ');
      if (isQuestionFooterLine(combined)) {
        return { footerIdx: i, footerText: combined, footerLower: combined.toLowerCase() };
      }
    }
  }
  return null;
}

function joinWrappedText(prev, next) {
  if (!prev) return next;
  if (!next) return prev;
  const last = prev[prev.length - 1];
  const first = next[0];
  const isCjk = (ch) => /[\u3000-\u9fff\uff00-\uffef]/.test(ch);
  return isCjk(last) && isCjk(first) ? `${prev}${next}` : `${prev} ${next}`;
}

function parseQuestionTabsLine(trimmedLine) {
  if (!/[☐☑]/.test(trimmedLine)) return null;
  if (!(/[✔✓]/.test(trimmedLine) || (trimmedLine.match(/☐/g) || []).length >= 2)) return null;
  const tabs = [];
  const re = /([☐☑✔✓])\s*([^☐☑✔✓←→]+)/g;
  let m;
  while ((m = re.exec(trimmedLine)) !== null) {
    const glyph = m[1];
    const label = m[2].trim();
    if (!label) continue;
    tabs.push({
      label,
      done: glyph === '☑' || glyph === '✔' || glyph === '✓',
      isSubmit: /^submit$/i.test(label) || /^提交$/.test(label),
    });
  }
  return tabs.length >= 2 ? tabs : null;
}

function anchorOptionBlockStart(dialogBody, optStartRe, isQuestionStepLine) {
  let prevNum = Infinity;
  let firstOptIdx = -1;
  let optCount = 0;
  for (let i = dialogBody.length - 1; i >= 0; i--) {
    const line = dialogBody[i];
    if (PURE_BOX_RE.test(line.trim)) {
      if (optCount > 0) break;
      continue;
    }
    const om = line.raw.match(optStartRe);
    if (om) {
      const n = Number(om[3]);
      if (optCount === 0 || n < prevNum) {
        optCount++;
        prevNum = n;
        firstOptIdx = i;
        if (n === 1) break;
        continue;
      }
      break;
    }
    if (optCount === 0) {
      if (/^[>❯›]\s*/.test(line.trim) || /[?？:：]$/.test(line.trim) || isQuestionStepLine(line.trim) || parseQuestionTabsLine(line.trim)) {
        return dialogBody.length;
      }
    } else if (line.indent === 0 && (/[?？:：]$/.test(line.trim) || isQuestionStepLine(line.trim))) {
      break;
    }
  }
  return optCount > 0 && firstOptIdx >= 0 ? firstOptIdx : dialogBody.length;
}

function extractPermissionPreFields(preLines) {
  let header = '';
  let mode = 'top';
  const reasonLines = [];
  const cmdLines = [];
  const promptLines = [];
  const looseCmdLines = [];
  const permPromptRe = /^(?:run this command\??|do you want to (?:proceed|run)\??|do you want to run\b.*\??|would you like to run\b.*\??|allow this (?:command|tool)\??|approve\b.*\??|execute this command\??|run command\??)$/i;

  for (let i = 0; i < preLines.length; i++) {
    const line = preLines[i];
    const t = line.trim;
    if (!t || PURE_BOX_RE.test(t)) continue;
    if (!header && !reasonLines.length && !cmdLines.length && /^(?:command|bash command|permission|tool permission)$/i.test(t)) {
      header = t;
      continue;
    }
    const reasonMatch = t.match(/^Reason\s*:\s*(.*)$/i);
    if (reasonMatch) {
      mode = 'reason';
      if (reasonMatch[1]?.trim()) reasonLines.push(reasonMatch[1].trim());
      continue;
    }
    const reqMatch = t.match(/^Requesting permission for\s*:\s*(.*)$/i);
    if (reqMatch) {
      mode = 'command';
      if (reqMatch[1]?.trim()) cmdLines.push(reqMatch[1].trim());
      continue;
    }
    if (permPromptRe.test(t)) {
      mode = 'prompt';
      promptLines.push(t);
      continue;
    }
    if (mode === 'reason') {
      reasonLines.push(t);
    } else if (mode === 'command') {
      cmdLines.push(line.raw.replace(/^ {2}/, ''));
    } else if (mode === 'prompt') {
      promptLines.push(t);
    } else {
      looseCmdLines.push(line.raw.replace(/^ {2}/, ''));
    }
  }
  const reason = reasonLines.reduce((acc, s) => joinWrappedText(acc, s), '').trim();
  const cmdSource = cmdLines.length ? cmdLines : looseCmdLines;
  const commandPreview = cmdSource.join('\n').trim();
  const title = promptLines.join(' ').trim() || L('是否允许执行？', 'Allow this action?');
  return { header, reason, commandPreview, title };
}

/**
 * Pure structured parser for interactive permission approvals & question / multi-choice / Write-in TUI
 * prompts across AGY, Claude Code, and Codex CLI.
 * Returns `null` when the terminal snippet is not an active interactive chooser/permission dialog.
 */
export function parseInteractivePrompt(rawText, agent = '') {
  const normAgent = String(agent || '').toLowerCase();
  if (!rawText || normAgent === 'shell') return null;

  const clean = stripAnsi(rawText);
  const nonEmpty = [];
  for (const raw of clean.split('\n')) {
    const unboxed = unboxLine(raw).replace(/\s+$/, '');
    const trim = unboxed.trim();
    if (!trim) continue;
    const indent = unboxed.match(/^(\s*)/)[1].length;
    nonEmpty.push({ raw: unboxed, trim, indent });
  }
  if (nonEmpty.length < 3) return null;

  const win = nonEmpty.slice(-40);
  const bottom4 = win.slice(Math.max(0, win.length - 4));
  if (bottom4.some((l) => QUESTION_CHAT_CHROME_GUARD_RE.test(l.trim))) {
    return null;
  }

  const optStartRe = /^(\s*)([>❯›▸▶])?\s*([1-9])\.\s+(.*)$/;
  const footer = locateMenuFooter(win, optStartRe);
  if (!footer) return null;

  const { footerIdx, footerText, footerLower } = footer;
  const body = win.slice(0, footerIdx);
  if (!body.length) return null;

  const joinedBody = body.map((l) => l.trim).join('\n');
  if (STARTUP_MODAL_GUARD_RE.test(joinedBody)) return null;

  const isQuestionStepLine = (t) => /^(?:question|问题)\s*\d+\s*(?:\/|of)\s*\d+(?:\s*\([^)]*\))?(?:\s*[:：]\s*.*)?$/i.test(t);

  // Walk bottom-up from the footer line to isolate ONLY the active bottom-most chooser block,
  // preventing numbered markdown lists or agent reasoning higher up in scrollback from bleeding in.
  let dialogStart = 0;
  let boxHeader = '';
  let seenOpt = false;
  let seenOptOne = false;
  for (let i = body.length - 1; i >= 0; i--) {
    const t = body[i].trim;
    if (PURE_BOX_RE.test(t)) {
      dialogStart = i + 1;
      let k = i - 1;
      while (k >= 0 && PURE_BOX_RE.test(body[k].trim)) k--;
      if (k >= 0 && /^(?:command|bash command|permission|tool permission)$/i.test(body[k].trim)) {
        boxHeader = body[k].trim;
      }
      break;
    }
    const om = body[i].raw.match(optStartRe);
    if (om) {
      const n = Number(om[3]);
      if (seenOptOne || (seenOpt && n > 1 && i + 1 < body.length && /^\s*(?:question|问题)\b/i.test(body[i + 1].trim))) {
        dialogStart = i + 1;
        break;
      }
      seenOpt = true;
      if (n === 1) seenOptOne = true;
      continue;
    }
    if (seenOptOne && (/^\?\s+/.test(t) || /^[●▸]\s+/.test(t))) {
      dialogStart = i + 1;
      break;
    }
    if (isQuestionStepLine(t) || parseQuestionTabsLine(t)) {
      dialogStart = i;
      break;
    }
  }
  const dialogBody = body.slice(dialogStart);
  const firstOptIdx = anchorOptionBlockStart(dialogBody, optStartRe, isQuestionStepLine);
  const preLines = dialogBody.slice(0, firstOptIdx);
  const optionSlice = dialogBody.slice(firstOptIdx);

  let stepCurrent = null;
  let stepTotal = null;
  let inlineTitle = '';
  let tabs = [];
  let hasQuestionBanner = false;
  const preOptionTitleLines = [];
  let inWriteInCue = false;

  for (let i = 0; i < preLines.length; i++) {
    const line = preLines[i];
    const lt = line.trim;
    if (!lt || PURE_BOX_RE.test(lt)) continue;

    const parsedTabs = parseQuestionTabsLine(lt);
    if (parsedTabs) {
      tabs = parsedTabs;
      hasQuestionBanner = true;
      continue;
    }
    if (/^(?:question|问题)$/i.test(lt)) {
      hasQuestionBanner = true;
      continue;
    }
    const stepMatch = lt.match(/^(?:question|问题)\s*(\d+)\s*(?:\/|of)\s*(\d+)(?:\s*\([^)]*\))?(?:\s*[:：]\s*(.*))?$/i);
    if (stepMatch) {
      stepCurrent = Number(stepMatch[1]);
      stepTotal = Number(stepMatch[2]);
      hasQuestionBanner = true;
      const rest = String(stepMatch[3] || '').trim();
      if (rest) inlineTitle = rest;
      continue;
    }
    const ll = lt.toLowerCase();
    if (/^[>❯›]\s*/.test(lt) || ll.startsWith('write-in') || ll.startsWith('type something') || ll.startsWith('notes:') || ll.startsWith('your answer')) {
      inWriteInCue = true;
      continue;
    }
    preOptionTitleLines.push(lt);
  }

  const options = [];
  let foundCursor = false;
  let hasAnyCheckbox = false;
  for (let i = 0; i < optionSlice.length; i++) {
    const line = optionSlice[i];
    if (!line.trim || PURE_BOX_RE.test(line.trim)) continue;

    const optMatch = line.raw.match(optStartRe);
    if (optMatch) {
      const optIndent = optMatch[1].length;
      const cursor = Boolean(optMatch[2]);
      const num = Number(optMatch[3]);
      let rest = optMatch[4].trim();
      let checked = false;
      let rowCheckbox = false;

      const cbMatch = rest.match(/^(?:\[( |x|X|✓|✔)\]|([☐☑]))\s*(.*)$/);
      if (cbMatch) {
        rowCheckbox = true;
        hasAnyCheckbox = true;
        const mark = cbMatch[1] || cbMatch[2] || '';
        checked = mark === 'x' || mark === 'X' || mark === '✓' || mark === '✔' || mark === '☑';
        rest = (cbMatch[3] || '').trim();
      }

      const recommended = RECOMMENDED_TAG_RE.test(rest);
      const labelClean = rest.replace(RECOMMENDED_TAG_RE, '').replace(/\s{2,}/g, ' ').trim();
      const isWriteIn = WRITEIN_LABEL_RE.test(labelClean) || /\bwrite-in(?:\.{3}|…)?$/i.test(labelClean);
      let writeInTrigger = 'enter';
      if (isWriteIn) {
        if (/^none of the above$/i.test(labelClean) && footerLower.includes('tab')) {
          writeInTrigger = 'tab';
        } else if (/^type something\.?$/i.test(labelClean) && (normAgent === 'claude' || footerLower.includes('enter to select'))) {
          writeInTrigger = 'direct';
        }
      }

      if (cursor) foundCursor = true;
      options.push({
        index: options.length,
        number: num,
        indent: optIndent,
        label: labelClean || rest,
        description: '',
        recommended,
        checked,
        rowCheckbox,
        active: cursor,
        isWriteIn,
        writeInTrigger,
      });
      continue;
    }

    if (options.length) {
      const prevOpt = options[options.length - 1];
      if (line.indent >= prevOpt.indent + 3 && prevOpt.indent <= 4) {
        prevOpt.description = joinWrappedText(prevOpt.description, line.trim);
      } else if (line.indent >= prevOpt.indent + 2 && prevOpt.description) {
        prevOpt.description = joinWrappedText(prevOpt.description, line.trim);
      } else if (line.indent >= prevOpt.indent + 2 && !prevOpt.description && prevOpt.isWriteIn === false && prevOpt.label.length < 28 && !/[？?]$/.test(line.trim)) {
        prevOpt.description = joinWrappedText(prevOpt.description, line.trim);
      } else {
        prevOpt.label = joinWrappedText(prevOpt.label, line.trim);
      }
    }
  }

  const footerHasToggle = /\bspace(?:\s+to)?\s+toggle\b/i.test(footerText);
  const footerAllowsWriteIn = /(?:submit|confirm|select)/i.test(footerLower) && /(?:esc|back|cancel|notes)/i.test(footerLower);
  const inWriteInMode = options.length === 0 && (hasQuestionBanner || stepCurrent != null) && inWriteInCue && footerAllowsWriteIn;

  if (!inWriteInMode && (options.length < 2 || (!foundCursor && !hasAnyCheckbox))) {
    return null;
  }

  const activeIdx = options.findIndex((o) => o.active);
  const resolvedActive = activeIdx >= 0 ? activeIdx : 0;

  if (!inWriteInMode) {
    const optLabels = options.map((o) => o.label.toLowerCase());
    const hasApproveOpt = optLabels.some((t) => /^(?:yes\b|allow\b|always allow\b|approve\b|run\b|proceed\b|confirm\b|accept\b|grant\b)/.test(t));
    const hasRejectOpt = optLabels.some((t) => /^(?:no\b|deny\b|reject\b|cancel\b|decline\b|abort\b)/.test(t));
    const joinedPre = preLines.map((l) => l.trim).join('\n');
    const hasFooterPermCue = /(?:tab\s+(?:to\s+)?amend|edit\/expand|ctrl\+g)/i.test(footerLower);
    const hasBodyPermCue = /(?:run this command\?|requesting permission\b|do you want to (?:proceed|run)|would you like to run|allow this (?:command|tool)|approve this|permission required|^reason:)/im.test(joinedPre);
    if (hasApproveOpt && hasRejectOpt && (hasFooterPermCue || hasBodyPermCue) && !hasQuestionBanner) {
      const { header, reason, commandPreview, title } = extractPermissionPreFields(preLines);
      const resolvedHeader = header || boxHeader;
      const inferredAgent = normAgent || (hasFooterPermCue || /\brequesting permission\b/i.test(joinedPre) ? 'agy' : 'claude');
      return {
        kind: 'permission',
        agent: inferredAgent,
        header: resolvedHeader,
        reason,
        commandPreview,
        title,
        activeIndex: resolvedActive,
        options: options.map(({ indent: _indent, rowCheckbox: _rc, ...rest }) => rest),
        actions: {
          hasAmend: /tab\s+(?:to\s+)?amend|\bamend\b/i.test(footerLower),
          hasExpand: /ctrl\+g|edit\/expand/i.test(footerLower),
          hasSubmit: true,
          hasCancel: /\b(?:esc|cancel|reject|deny)\b/i.test(footerLower),
        },
        footerText,
      };
    }
  }

  const multiSelect = hasAnyCheckbox || footerHasToggle;
  const title = inlineTitle || preOptionTitleLines.join(' ').trim() || L('请选择一个选项', 'Choose an option');

  const inferredAgent = normAgent || (
    tabs.length || footerLower.includes('enter to select')
      ? 'claude'
      : (footerLower.includes('tab or esc to add notes') || (stepCurrent != null && !inlineTitle && options.some((o) => !o.rowCheckbox))
        ? 'codex'
        : 'agy')
  );

  return {
    kind: 'question',
    agent: inferredAgent,
    title,
    stepCurrent,
    stepTotal,
    tabs,
    multiSelect,
    activeIndex: resolvedActive,
    inWriteInMode,
    options: options.map(({ indent: _indent, rowCheckbox: _rc, ...rest }) => rest),
    actions: {
      hasPrev: footerText.includes('←') || /\bprev\b|\bswitch\b|←\/→/i.test(footerLower),
      hasNext: footerText.includes('→') || /\bnext\b|\bswitch\b|←\/→/i.test(footerLower),
      hasToggle: footerHasToggle,
      hasSubmit: /\b(?:enter|submit|confirm|select)\b/i.test(footerLower),
      hasSkip: /\b(?:esc|skip|cancel|back)\b/i.test(footerLower),
      hasTabNotes: /\btab\b/i.test(footerLower),
    },
    footerText,
  };
}

const TRAILING_OPEN_URL_RE = /(?:https?:\/\/|file:\/\/\/)[^\s<>"'`\u3000-\u303F\uFF01-\uFF65]*$/i;
const URL_CONT_START_RE = /^[A-Za-z0-9\-._~:/?#%@&=+;]/;
const NEW_URL_START_RE = /^(?:https?:\/\/|file:\/\/)/i;
const DSH_CLI_BANNER_RE = /^\[deepseek-harness\]\s+(?:session=|permissions=|connected\b|current\s+|available\s+|usage:|commands:|switched\s+|note:|releasing\s+idle\b|当前模型不支持原生)/i;
const DSH_TURN_ERROR_RE = /^\[dsh\]\s*(?:turn\s+)?error:\s*(.+)$/i;
const DSH_OUTPUT_BLOCK_START_RE = /^(?:\s*[❯›](?:\s|$)|\[thought\](?:\s|$)|●(?:\s|$)|\s*⎿(?:\s|$)|\[(?:dsh|deepseek-harness|permission)\]|────{3,}|\s*[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s*Thinking|\^C\b|Esc\s*\[)/i;

function isUrlWrapContinuation(prev, nextTrim) {
  if (!prev || !nextTrim) return false;
  if (NEW_URL_START_RE.test(nextTrim)) return false;
  return TRAILING_OPEN_URL_RE.test(prev) && URL_CONT_START_RE.test(nextTrim);
}

function joinTerminalWrappedLine(prev, nextTrim) {
  if (!prev) return nextTrim;
  if (!nextTrim) return prev;
  if (isUrlWrapContinuation(prev, nextTrim)) return `${prev}${nextTrim}`;
  if (/[A-Za-z0-9]-$/.test(prev) && /^[a-z0-9]/.test(nextTrim)) return `${prev}${nextTrim}`;
  return joinWrappedText(prev, nextTrim);
}

export function cleanTerminalToMarkdown(raw, _agent) {
  const isDsh = String(_agent || '').toLowerCase() === 'dsh';
  const cleaned = formatTerminalText(raw);
  const lines = cleaned.split('\n').map((l) => l.replace(/\s+$/, ''));
  while (lines.length > 0) {
    const t = lines[lines.length - 1];
    if (!t.trim() || PURE_BOX_RE.test(t) || EMPTY_PROMPT_RE.test(t) || TUI_CHROME_RE.test(t) || WORKED_FOR_RE.test(t)) {
      lines.pop();
    } else break;
  }
  const out = [];
  let inFence = false;
  let lastKind = 'none';
  let lastRawIndent = 0;
  let lastRawLen = 0;
  for (let i = 0; i < lines.length; i++) {
    let l = lines[i];
    const boxWrap = l.match(/^\s*│\s?(.*?)\s?│\s*$/);
    if (boxWrap) l = boxWrap[1];
    if (/^\s*```/.test(l)) {
      inFence = !inFence;
      out.push(l.replace(/^ {1,2}(?=```)/, ''));
      lastKind = 'fence';
      continue;
    }
    if (inFence) {
      out.push(l);
      continue;
    }
    if (isDsh) {
      const trimDsh = l.trim();
      if (DSH_CLI_BANNER_RE.test(trimDsh)) continue;
      const dshErr = trimDsh.match(DSH_TURN_ERROR_RE);
      if (dshErr) {
        out.push(L(`> ⚠️ **DSH 执行错误**：${dshErr[1].trim()}`, `> ⚠️ **DSH turn error**: ${dshErr[1].trim()}`));
        lastKind = 'quote';
        lastRawIndent = 0;
        lastRawLen = 0;
        continue;
      }
    }
    if (TUI_CHROME_RE.test(l) || EMPTY_PROMPT_RE.test(l) || WORKED_FOR_RE.test(l)) continue;
    if (PURE_BOX_RE.test(l)) {
      const ruleChars = l.replace(/\s+/g, '');
      if (ruleChars.length >= 4 && ruleChars.length <= 18 && /^[─━═]+$/.test(ruleChars)) out.push('---');
      lastKind = 'none';
      continue;
    }
    if (!l.trim()) {
      out.push('');
      lastKind = 'blank';
      lastRawLen = 0;
      continue;
    }
    const rawIndent = l.match(/^(\s*)/)[1].length;
    const rawLen = l.length;

    const subBullet = l.match(/^(\s{4,})[•●▪]\s+(.*)$/);
    if (subBullet) {
      out.push(`  - ${escapeDunderToolIds(subBullet[2])}`);
      lastKind = 'list';
      lastRawIndent = rawIndent;
      lastRawLen = rawLen;
      continue;
    }
    const topBullet = l.match(/^\s*[•●▪]\s+(.*)$/);
    if (topBullet) {
      out.push(`- ${escapeDunderToolIds(topBullet[1])}`);
      lastKind = 'list';
      lastRawIndent = rawIndent;
      lastRawLen = rawLen;
      continue;
    }
    const subOrd = l.match(/^(\s{4,})(\d+\.\s+.*)$/);
    if (subOrd) {
      out.push(`  ${subOrd[2]}`);
      lastKind = 'list';
      lastRawIndent = rawIndent;
      lastRawLen = rawLen;
      continue;
    }
    const topOrd = l.match(/^\s{0,3}(\d+\.\s+.*)$/);
    if (topOrd) {
      out.push(topOrd[1]);
      lastKind = 'list';
      lastRawIndent = rawIndent;
      lastRawLen = rawLen;
      continue;
    }
    const rec = l.match(/^\s*⏺\s+(.*)$/);
    if (rec) {
      out.push(rec[1]);
      lastKind = 'prose';
      lastRawIndent = rawIndent;
      lastRawLen = rawLen;
      continue;
    }
    const sub = l.match(/^\s*⎿\s+(.*)$/);
    if (sub) {
      out.push(`> ${sub[1]}`);
      lastKind = 'quote';
      lastRawIndent = rawIndent;
      lastRawLen = rawLen;
      continue;
    }
    const hd = l.match(/^\s{0,4}(#{1,4}\s+.*)$/);
    if (hd) {
      out.push(hd[1]);
      lastKind = 'heading';
      lastRawIndent = rawIndent;
      lastRawLen = rawLen;
      continue;
    }
    const usr = l.match(/^\s*([❯›])\s+(.+)$/);
    if (usr && !/^Ask Codex to do anything$/i.test(usr[2].trim()) && !/^[❯›>]+$/.test(usr[2].trim())) {
      if (isTuiMenuSelectionLine(lines, i, usr[2])) {
        out.push(`${usr[1]} ${usr[2].trim()}`);
      } else {
        out.push('', L(`> **用户输入**：${usr[2].trim()}`, `> **User input**: ${usr[2].trim()}`), '');
      }
      lastKind = 'user';
      lastRawLen = 0;
      continue;
    }

    const trimLine = l.trim();
    if (/^[❯›>]+(?:\s+[❯›>]+)*$/.test(trimLine)) {
      continue;
    }
    const startsBlockSyntax = /^(?:[-*+]\s+|>\s?|#{1,4}\s+|\||```|---|\*\*\*|___|[▸○])/.test(trimLine);
    if (!startsBlockSyntax && out.length > 0) {
      const prevOut = out[out.length - 1];
      const urlCont = (lastKind === 'list' || lastKind === 'prose') && isUrlWrapContinuation(prevOut, trimLine);
      const listCont = lastKind === 'list' && rawIndent >= Math.max(2, lastRawIndent);
      const proseCont = lastKind === 'prose' && rawIndent >= 2 && lastRawLen >= 52;
      if (urlCont || listCont || proseCont) {
        out[out.length - 1] = joinTerminalWrappedLine(prevOut, escapeDunderToolIds(trimLine));
        lastRawLen = rawLen;
        continue;
      }
    }

    if (l.startsWith('  ') && !/^ {4}/.test(l)) l = l.slice(2);
    out.push(escapeDunderToolIds(l));
    lastKind = startsBlockSyntax ? 'other' : 'prose';
    lastRawIndent = rawIndent;
    lastRawLen = rawLen;
  }
  return out.join('\n').replace(/\n{3,}/g, '\n\n').trim();
}

function escapeDunderToolIds(line) {
  if (!line || !line.includes('__')) return line;
  return line
    .split(/(`[^`]*`)/g)
    .map((seg, idx) => (idx % 2 === 1
      ? seg
      : seg.replace(/(^|[^\w`/])([A-Za-z][A-Za-z0-9]*(?:__[A-Za-z0-9_]+)+)(?=[^\w`]|$)/g, '$1`$2`')))
    .join('');
}

export function parseTerminalTurns(raw, agent) {
  const cleaned = formatTerminalText(raw);
  const lines = cleaned.split('\n').map((l) => l.replace(/\s+$/, ''));
  while (lines.length > 0) {
    const t = lines[lines.length - 1];
    if (!t.trim() || PURE_BOX_RE.test(t) || EMPTY_PROMPT_RE.test(t) || TUI_CHROME_RE.test(t) || WORKED_FOR_RE.test(t)) lines.pop();
    else break;
  }
  const normAgent = String(agent || '').toLowerCase();
  const isAgy = normAgent === 'agy';
  const isDsh = normAgent === 'dsh';
  const turns = [];
  let buf = [];
  const flushAsst = () => {
    const md = cleanTerminalToMarkdown(buf.join('\n'), agent);
    if (md) turns.push({ role: 'assistant', text: md });
    buf = [];
  };
  let prevNonEmpty = '';
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    const pm = l.match(/^\s*[❯›]\s+(.+)$/);
    if (
      pm
      && !/^Ask Codex to do anything$/i.test(pm[1].trim())
      && !/^[❯›>]+(?:\s+[❯›>]+)*$/.test(pm[1].trim())
      && !isTuiMenuSelectionLine(lines, i, pm[1])
    ) {
      let promptText = pm[1].trim();
      if (isDsh) {
        let j = i + 1;
        while (j < lines.length) {
          const nextRaw = lines[j];
          const nextTrim = nextRaw.trim();
          if (
            !nextTrim
            || PURE_BOX_RE.test(nextTrim)
            || EMPTY_PROMPT_RE.test(nextTrim)
            || TUI_CHROME_RE.test(nextTrim)
            || WORKED_FOR_RE.test(nextTrim)
            || DSH_OUTPUT_BLOCK_START_RE.test(nextRaw)
          ) {
            break;
          }
          const prevRaw = lines[j - 1];
          if (!/\s$/.test(prevRaw) && (prevRaw.length >= 50 || /[\u4e00-\u9fff\u3000-\u303f\uff00-\uffefA-Za-z0-9/_.\])-]$/.test(prevRaw))) {
            promptText += nextTrim;
          } else {
            promptText = `${promptText}\n${nextTrim}`;
          }
          j++;
        }
        i = j - 1;
      }
      flushAsst();
      turns.push({ role: 'user', text: promptText });
      prevNonEmpty = lines[i].trim() || l.trim();
      continue;
    }
    const agyPrompt = isAgy && PURE_BOX_RE.test(prevNonEmpty) ? l.match(/^\s*>\s+(.+)$/) : null;
    if (agyPrompt && !isTuiMenuSelectionLine(lines, i, agyPrompt[1])) {
      let promptText = agyPrompt[1].trim();
      let j = i + 1;
      while (j < lines.length) {
        const nextRaw = lines[j];
        const nextTrim = nextRaw.trim();
        if (
          !/^  \S/.test(nextRaw)
          || PURE_BOX_RE.test(nextTrim)
          || EMPTY_PROMPT_RE.test(nextTrim)
          || TUI_CHROME_RE.test(nextTrim)
          || WORKED_FOR_RE.test(nextTrim)
          || /^\s*[○●▸•…❯›>]/.test(nextRaw)
        ) {
          break;
        }
        const prevLine = lines[j - 1];
        if (prevLine.length >= 80 && !/\s$/.test(prevLine) && !/^[A-Z]/.test(nextTrim)) {
          promptText += nextTrim;
        } else {
          promptText = joinWrappedText(promptText, nextTrim);
        }
        j++;
      }
      flushAsst();
      turns.push({ role: 'user', text: promptText });
      prevNonEmpty = lines[j - 1].trim() || prevNonEmpty;
      i = j - 1;
      continue;
    }
    buf.push(l);
    if (l.trim()) prevNonEmpty = l.trim();
  }
  flushAsst();
  return turns;
}
