// starfane web console — zero-dependency safe Markdown renderer
import { CODE_COLLAPSE_LINES, parseLeadingSlashToken } from './constants.js';
import { copyText, h, span } from './dom.js';
import { L } from './i18n.js';
import { expandMathText, isLikelyLatexDocument, renderMathNode, tokenizeInlineMath } from './math.js';

export function isSafeUrl(url) {
  const u = String(url || '').trim();
  return /^(https?:\/\/|file:\/\/)/i.test(u);
}

function decodeFileHrefDisplay(rawUrl) {
  try {
    return decodeURIComponent(String(rawUrl || '').replace(/^file:\/\/(?:localhost)?/i, ''));
  } catch {
    return String(rawUrl || '');
  }
}

function isStandaloneCodeHttpUrl(raw) {
  const s = String(raw || '').trim();
  if (!s || /\s/.test(s) || !/^https?:\/\/[^\s<>"{}|\\^`]+$/i.test(s)) return null;
  try {
    const u = new URL(s);
    return (u.protocol === 'http:' || u.protocol === 'https:') && u.hostname ? s : null;
  } catch {
    return null;
  }
}

function isStandaloneCodeFileUrl(raw) {
  const s = String(raw || '').trim();
  if (!s || /\s/.test(s)) return null;
  return /^file:\/\/\/[^\s<>"'`]+$/i.test(s) ? s : null;
}

function splitBareUrlTrailing(raw) {
  let url = String(raw || '');
  let trailing = '';
  while (url.length) {
    const ch = url[url.length - 1];
    if (ch === '.' || ch === ',' || ch === ';' || ch === ':' || ch === '!' || ch === '?' || ch === '\'' || ch === '"') {
      trailing = ch + trailing;
      url = url.slice(0, -1);
      continue;
    }
    if (ch === ')' || ch === ']' || ch === '}') {
      const openCh = ch === ')' ? '(' : ch === ']' ? '[' : '{';
      let opens = 0;
      let closes = 0;
      for (let k = 0; k < url.length; k++) {
        if (url[k] === openCh) opens++;
        else if (url[k] === ch) closes++;
      }
      if (closes > opens) {
        trailing = ch + trailing;
        url = url.slice(0, -1);
        continue;
      }
    }
    break;
  }
  return [url, trailing];
}

const INLINE_RE_SRC = '`([^`\\n]+)`|!\\[((?:[^\\]\\n`]|`[^`\\n]+`)*)\\]\\(([^)\\n]+)\\)|\\[((?:!\\[(?:[^\\]\\n`]|`[^`\\n]+`)*\\]\\([^)\\n]+\\)|[^\\]\\n`]|`[^`\\n]+`)+)\\]\\(([^)\\n]+)\\)|\\*\\*((?:[^*\\n`]|\\*(?!\\*)|`[^`\\n]+`)+?)\\*\\*|__([^_\\n`]+?)__|~~((?:[^~\\n`]|~(?!~)|`[^`\\n]+`)+?)~~|\\*((?:[^*\\n`]|`[^`\\n]+`)+?)\\*|<((?:https?:\\/\\/)[^\\s<>]+)>|\\b(https?:\\/\\/[^\\s<>\'"`\\u3000-\\u303F\\uFF01-\\uFF0F\\uFF1A-\\uFF20\\uFF3B-\\uFF40\\uFF5B-\\uFF65]+)|(<[bB][rR]\\s*\\/?>)|<(b|strong|i|em|u|s|del|code|sub|sup)>((?:(?!<\\/\\13>)[^\\n])+?)<\\/\\13>|<[iI][mM][gG]\\s+([^>\\n]+?)\\s*\\/?>';
const INLINE_RE_POOL = Array.from({ length: 5 }, () => new RegExp(INLINE_RE_SRC, 'g'));
const INLINE_HINT_RE = /[`*_[~<]|https?:\/\//;
const INLINE_HTML_TAG_MAP = { b: 'strong', strong: 'strong', i: 'em', em: 'em', u: 'u', s: 'del', del: 'del', sub: 'sub', sup: 'sup' };

function parseMdDestination(raw, allowBareSpacedImage = false) {
  let s = String(raw || '').trim();
  if (!s) return null;
  let title = '';
  if (s.startsWith('<')) {
    const endAngle = s.indexOf('>', 1);
    if (endAngle <= 1) return null;
    const url = s.slice(1, endAngle).trim();
    const rest = s.slice(endAngle + 1).trim();
    if (rest) {
      const tm = rest.match(/^(?:"([^"\n]*)"|'([^'\n]*)')$/);
      if (!tm) return null;
      title = tm[1] ?? tm[2] ?? '';
    }
    return url ? { url, title } : null;
  }
  const titleMatch = s.match(/^(.+?)\s+(?:"([^"\n]*)"|'([^'\n]*)')\s*$/);
  if (titleMatch) {
    s = titleMatch[1].trim();
    title = titleMatch[2] ?? titleMatch[3] ?? '';
  }
  if (/\s/.test(s)) {
    if (allowBareSpacedImage && /\.(?:png|jpe?g|gif|webp|bmp|svg|ico)(?:[?#][^\s]*)?$/i.test(s)) {
      return { url: s, title };
    }
    return null;
  }
  return s ? { url: s, title } : null;
}

function parseSafeHtmlImgTag(attrStr) {
  const attrs = {};
  const re = /([a-zA-Z_:][\w:-]*)\s*(?:=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
  let m;
  while ((m = re.exec(String(attrStr || ''))) !== null) {
    const k = m[1].toLowerCase();
    const v = m[2] ?? m[3] ?? m[4] ?? '';
    attrs[k] = v;
  }
  const src = (attrs.src || '').trim();
  if (!src) return null;
  const cleanDim = (val) => (/^\d+(?:px|%)?$/i.test(String(val || '').trim()) ? String(val).trim() : null);
  return {
    src,
    alt: attrs.alt || '',
    title: attrs.title || '',
    width: cleanDim(attrs.width),
    height: cleanDim(attrs.height),
  };
}

function buildSafeImageNode(rawSrc, alt, title, opts, { inLink = false, width = null, height = null } = {}) {
  const imgUrl = opts?.resolveImage?.(rawSrc);
  const allowedUrl = imgUrl && (
    /^\/api\/files\/view\?/i.test(imgUrl)
    || /^data:image\//i.test(imgUrl)
    || /^https?:\/\//i.test(imgUrl)
  ) ? imgUrl : null;
  if (!allowedUrl) return null;

  const styleParts = [];
  if (width) styleParts.push(`width:${/^\d+$/.test(width) ? `${width}px` : width};max-width:100%`);
  if (height) styleParts.push(`height:${/^\d+$/.test(height) ? `${height}px` : height}`);

  const imgProps = {
    class: inLink ? 'md-img md-img-inline' : 'md-img',
    src: allowedUrl,
    alt: alt || '',
    title: title || null,
    loading: 'lazy',
    referrerpolicy: /^https?:\/\//i.test(allowedUrl) ? 'no-referrer' : null,
    style: styleParts.length ? styleParts.join(';') : null,
  };
  if (!inLink && !/^data:/i.test(allowedUrl)) {
    imgProps.onclick = () => {
      window.open(allowedUrl, '_blank', 'noopener,noreferrer');
    };
  }
  const imgEl = h('img', imgProps);
  imgEl.addEventListener('error', () => {
    const fallbackLabel = alt || String(rawSrc || '').split('/').pop() || 'image';
    const isClickableHref = !inLink && (/^\/api\/files\/view\?/i.test(allowedUrl) || /^https?:\/\//i.test(allowedUrl));
    const fallbackNode = isClickableHref
      ? h('span', { class: 'md-img-fallback' },
          h('span', null, `${L('图片加载失败', 'Image unavailable')}: `),
          h('a', { href: allowedUrl, target: '_blank', rel: 'noopener noreferrer', class: 'md-link' }, fallbackLabel))
      : h('span', { class: 'md-img-fallback' }, `${L('图片加载失败', 'Image unavailable')}: ${fallbackLabel}`);
    imgEl.replaceWith(fallbackNode);
  }, { once: true });
  return imgEl;
}

export function renderInlineMd(text, depth = 0, inLink = false, mathSlots = null, opts = null) {
  const out = [];
  let s = String(text || '');
  if (!s || depth > 4) return s ? [s] : out;
  if (depth === 0 && mathSlots === null) {
    const tok = tokenizeInlineMath(s);
    s = tok.text;
    mathSlots = tok.slots;
  }
  const pushText = (chunk) => {
    if (!chunk) return;
    if (mathSlots) out.push(...expandMathText(chunk, mathSlots));
    else out.push(chunk);
  };
  if (!INLINE_HINT_RE.test(s)) {
    pushText(s);
    return out;
  }
  const re = INLINE_RE_POOL[depth];
  re.lastIndex = 0;
  let last = 0;
  let m;
  while ((m = re.exec(s)) !== null) {
    if (m.index > last) pushText(s.slice(last, m.index));
    if (m[1] !== undefined) {
      if (!inLink) {
        const httpUrl = isStandaloneCodeHttpUrl(m[1]);
        if (httpUrl) {
          out.push(h('a', {
            href: httpUrl,
            target: '_blank',
            rel: 'noopener noreferrer',
            class: 'md-link md-code-link',
          }, h('code', { class: 'md-inline-code' }, m[1])));
          last = re.lastIndex;
          continue;
        }
        const fileUrl = isStandaloneCodeFileUrl(m[1]);
        if (fileUrl) {
          out.push(h('a', {
            href: fileUrl,
            class: 'md-link md-code-link md-file-link',
            'data-file-url': fileUrl,
            title: decodeFileHrefDisplay(fileUrl),
          }, h('code', { class: 'md-inline-code' }, m[1])));
          last = re.lastIndex;
          continue;
        }
      }
      out.push(h('code', { class: 'md-inline-code' }, m[1]));
    } else if (m[2] !== undefined) {
      const alt = m[2];
      const dest = parseMdDestination(m[3], true);
      const rawSrc = dest?.url || '';
      const imgNode = rawSrc ? buildSafeImageNode(rawSrc, alt, dest.title, opts, { inLink }) : null;
      if (imgNode) {
        out.push(imgNode);
      } else if (!inLink && rawSrc && isSafeUrl(rawSrc)) {
        out.push(h('a', { href: rawSrc, target: '_blank', rel: 'noopener noreferrer', class: 'md-link' }, alt || rawSrc));
      } else {
        out.push(alt ? `[${alt}]` : m[0]);
      }
    } else if (m[4] !== undefined) {
      const dest = parseMdDestination(m[5], false);
      if (!dest) {
        pushText(m[0]);
        last = re.lastIndex;
        continue;
      }
      const inner = renderInlineMd(m[4], depth + 1, true, mathSlots, opts);
      const rawHref = dest.url;
      const linkTitle = dest.title || null;
      if (!inLink && opts?.resolveLink && !/^https?:\/\//i.test(rawHref)) {
        const resolved = opts.resolveLink(rawHref);
        if (resolved && resolved.startsWith('#')) {
          out.push(h('a', { href: resolved, title: linkTitle, class: 'md-link md-anchor-link' }, inner));
          last = re.lastIndex;
          continue;
        }
        if (resolved && resolved.startsWith('/api/files/view?')) {
          out.push(h('a', { href: resolved, title: linkTitle, class: 'md-link' }, inner));
          last = re.lastIndex;
          continue;
        }
      }
      if (!inLink && isSafeUrl(rawHref)) {
        const isHttp = /^https?:\/\//i.test(rawHref);
        if (isHttp) {
          out.push(h('a', { href: rawHref, title: linkTitle, target: '_blank', rel: 'noopener noreferrer', class: 'md-link' }, inner));
        } else {
          out.push(h('a', {
            href: rawHref,
            class: 'md-link md-file-link',
            'data-file-url': rawHref,
            title: linkTitle || decodeFileHrefDisplay(rawHref),
          }, inner));
        }
      } else {
        out.push(...inner);
      }
    } else if (m[6] !== undefined || m[7] !== undefined) {
      out.push(h('strong', null, renderInlineMd(m[6] ?? m[7], depth + 1, inLink, mathSlots, opts)));
    } else if (m[8] !== undefined) {
      out.push(h('del', null, renderInlineMd(m[8], depth + 1, inLink, mathSlots, opts)));
    } else if (m[9] !== undefined) {
      out.push(h('em', null, renderInlineMd(m[9], depth + 1, inLink, mathSlots, opts)));
    } else if (m[10] !== undefined || m[11] !== undefined) {
      const raw = m[10] ?? m[11];
      const [cleanUrl, trailing] = m[11] !== undefined ? splitBareUrlTrailing(raw) : [raw, ''];
      if (!inLink && isSafeUrl(cleanUrl) && /^https?:\/\/[^\s/?#]+/i.test(cleanUrl)) {
        out.push(h('a', { href: cleanUrl, target: '_blank', rel: 'noopener noreferrer', class: 'md-link' }, cleanUrl));
        if (trailing) out.push(trailing);
      } else {
        pushText(m[0]);
      }
    } else if (m[12] !== undefined) {
      out.push(h('br'));
    } else if (m[13] !== undefined) {
      if (m[13] === 'code') {
        out.push(h('code', { class: 'md-inline-code' }, m[14]));
      } else {
        const tag = INLINE_HTML_TAG_MAP[m[13]] || m[13];
        out.push(h(tag, null, renderInlineMd(m[14], depth + 1, inLink, mathSlots, opts)));
      }
    } else if (m[15] !== undefined) {
      const parsedImg = opts?.resolveImage ? parseSafeHtmlImgTag(m[15]) : null;
      const imgNode = parsedImg
        ? buildSafeImageNode(parsedImg.src, parsedImg.alt, parsedImg.title, opts, {
            inLink,
            width: parsedImg.width,
            height: parsedImg.height,
          })
        : null;
      if (imgNode) out.push(imgNode);
      else pushText(m[0]);
    }
    last = re.lastIndex;
  }
  if (last < s.length) pushText(s.slice(last));
  return out;
}

function isClosingFence(line, fenceLen) {
  const t = line.trim();
  if (t.length < fenceLen) return false;
  for (let i = 0; i < t.length; i++) if (t.charCodeAt(i) !== 96) return false;
  return true;
}

function splitTableRow(line) {
  let s = line.trim();
  if (s.startsWith('|')) s = s.slice(1);
  if (s.endsWith('|') && (s.length < 2 || s[s.length - 2] !== '\\')) s = s.slice(0, -1);
  const cells = [];
  let cur = '';
  let codeTicks = 0;
  let inDollar = false;
  let inParenMath = false;

  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (ch === '`' && !inDollar && !inParenMath) {
      let run = 1;
      while (i + run < s.length && s[i + run] === '`') run++;
      if (!codeTicks) codeTicks = run;
      else if (run === codeTicks) codeTicks = 0;
      cur += s.slice(i, i + run);
      i += run - 1;
      continue;
    }
    if (!codeTicks && ch === '\\' && i + 1 < s.length) {
      const next = s[i + 1];
      if (!inDollar && !inParenMath && next === '(') {
        inParenMath = true;
        cur += '\\(';
        i++;
        continue;
      }
      if (inParenMath && next === ')') {
        inParenMath = false;
        cur += '\\)';
        i++;
        continue;
      }
      if (next === '|' && !inDollar && !inParenMath) {
        cur += '|';
        i++;
        continue;
      }
      cur += ch + next;
      i++;
      continue;
    }
    if (!codeTicks && !inParenMath && ch === '$') {
      inDollar = !inDollar;
      cur += '$';
      continue;
    }
    if (!codeTicks && !inDollar && !inParenMath && ch === '|') {
      cells.push(cur.trim());
      cur = '';
      continue;
    }
    cur += ch;
  }
  cells.push(cur.trim());
  return cells;
}

function isTableSep(line) {
  return /^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)+\|?\s*$/.test(line || '');
}

function tableAligns(line) {
  return splitTableRow(line).map((c) => (c.startsWith(':') && c.endsWith(':') ? 'center' : c.endsWith(':') ? 'right' : 'left'));
}

function stripCommonIndent(lines) {
  let minInd = Infinity;
  for (const ln of lines) {
    if (!/[█▀▄]/.test(ln)) continue;
    let ind = 0;
    while (ind < ln.length && (ln[ind] === ' ' || ln[ind] === '\u00a0')) ind++;
    if (ind < minInd) minInd = ind;
  }
  if (!Number.isFinite(minInd) || minInd <= 0) return lines;
  return lines.map((ln) => ln.slice(minInd));
}

function matchesQrFinder(rows, top, left, rOff, cOff, darkBit) {
  const lightBit = darkBit ^ 1;
  for (let dr = 0; dr < 7; dr++) {
    const row = rows[top + rOff + dr];
    if (!row) return false;
    for (let dc = 0; dc < 7; dc++) {
      const expected =
        (dr === 0 || dr === 6 || dc === 0 || dc === 6) ? darkBit :
        (dr === 1 || dr === 5 || dc === 1 || dc === 5) ? lightBit :
        darkBit;
      if (row[left + cOff + dc] !== expected) return false;
    }
  }
  return true;
}

/**
 * Detect and decode Unicode block QR codes (both half-block `█▀▄ ` and double-width `██  `,
 * normal and dark-terminal inverted polarity) into a compact `{ size, darkRows }` bitmatrix.
 * Returns null if the block does not match all three QR Finder Patterns.
 */
export function parseUnicodeQrMatrix(rawText) {
  const rawLines = String(rawText || '').replace(/\r\n?/g, '\n').split('\n');
  let start = 0;
  let end = rawLines.length - 1;
  while (start <= end && !rawLines[start].trim()) start++;
  while (end >= start && !rawLines[end].trim()) end--;
  if (end - start + 1 < 10) return null;

  const trimmed = stripCommonIndent(rawLines.slice(start, end + 1));
  if (trimmed.length > 200) return null;
  let hasHalf = false;
  let hasBlock = false;
  let maxW = 0;
  for (const ln of trimmed) {
    if (!/^[█▀▄ \u00a0]*$/.test(ln)) return null;
    if (/[▀▄]/.test(ln)) hasHalf = true;
    if (ln.includes('█')) hasBlock = true;
    if (ln.length > maxW) maxW = ln.length;
  }
  if (!hasHalf && !hasBlock) return null;

  let grid = [];
  if (hasHalf) {
    if (maxW < 21 || maxW > 200) return null;
    for (let i = 0; i < trimmed.length; i++) {
      const ln = trimmed[i];
      const topRow = new Uint8Array(maxW);
      const botRow = new Uint8Array(maxW);
      let anyBotOne = false;
      for (let c = 0; c < maxW; c++) {
        const ch = c < ln.length ? ln[c] : ' ';
        if (ch === '█') {
          topRow[c] = 1;
          botRow[c] = 1;
          anyBotOne = true;
        } else if (ch === '▀') {
          topRow[c] = 1;
        } else if (ch === '▄') {
          botRow[c] = 1;
          anyBotOne = true;
        }
      }
      grid.push(topRow);
      // Drop unused padding half-row when odd-height QR ends with `▀▀▀ ` line.
      if (!(i === trimmed.length - 1 && !anyBotOne && Math.abs(maxW - grid.length) <= 2)) {
        grid.push(botRow);
      }
    }
  } else {
    if (trimmed.length < 21 || maxW < 42 || maxW > 380) return null;
    const modW = Math.ceil(maxW / 2);
    let pairTotal = 0;
    let pairMatch = 0;
    for (const ln of trimmed) {
      const row = new Uint8Array(modW);
      for (let c = 0; c < modW; c++) {
        const a = ln[c * 2] === '█' ? 1 : 0;
        const b = c * 2 + 1 < ln.length && ln[c * 2 + 1] === '█' ? 1 : 0;
        pairTotal++;
        if (a === b) pairMatch++;
        row[c] = a;
      }
      grid.push(row);
    }
    if (!pairTotal || pairMatch / pairTotal < 0.95) return null;
  }

  let top = 0;
  let bottom = grid.length - 1;
  let left = 0;
  let right = grid[0].length - 1;
  const rowAll = (r, bit) => {
    const row = grid[r];
    for (let c = left; c <= right; c++) if (row[c] !== bit) return false;
    return true;
  };
  const colAll = (c, bit) => {
    for (let r = top; r <= bottom; r++) if (grid[r][c] !== bit) return false;
    return true;
  };

  // Detect uniform quiet border polarity and strip outer quiet rows/cols when Finder patterns match.
  let matchedBounds = null;
  for (const qBit of [0, 1]) {
    const edges = (rowAll(top, qBit) ? 1 : 0)
      + (rowAll(bottom, qBit) ? 1 : 0)
      + (colAll(left, qBit) ? 1 : 0)
      + (colAll(right, qBit) ? 1 : 0);
    if (edges < 1) continue;
    let t = top;
    let b = bottom;
    let l = left;
    let r = right;
    while (b - t + 1 > 21 && rowAll(t, qBit)) t++;
    while (b - t + 1 > 21 && rowAll(b, qBit)) b--;
    while (r - l + 1 > 21 && colAll(l, qBit)) l++;
    while (r - l + 1 > 21 && colAll(r, qBit)) r--;
    const hh = b - t + 1;
    const ww = r - l + 1;
    if (hh >= 21 && ww >= 21 && hh <= 181 && ww <= 181 && hh === ww) {
      const dBit = grid[t][l];
      if (
        matchesQrFinder(grid, t, l, 0, 0, dBit)
        && matchesQrFinder(grid, t, l, 0, ww - 7, dBit)
        && matchesQrFinder(grid, t, l, hh - 7, 0, dBit)
      ) {
        matchedBounds = { t, b, l, r, dBit };
        break;
      }
    }
  }
  if (!matchedBounds) {
    const hh = bottom - top + 1;
    const ww = right - left + 1;
    if (hh >= 21 && ww >= 21 && hh <= 181 && ww <= 181 && hh === ww) {
      const dBit = grid[top][left];
      if (
        matchesQrFinder(grid, top, left, 0, 0, dBit)
        && matchesQrFinder(grid, top, left, 0, ww - 7, dBit)
        && matchesQrFinder(grid, top, left, hh - 7, 0, dBit)
      ) {
        matchedBounds = { t: top, b: bottom, l: left, r: right, dBit };
      }
    }
  }
  if (!matchedBounds) return null;

  const { t: qTop, b: qBottom, l: qLeft, dBit: darkBit } = matchedBounds;
  const hMod = qBottom - qTop + 1;
  const wMod = matchedBounds.r - qLeft + 1;

  const modules = [];
  for (let r = 0; r < hMod; r++) {
    const row = new Uint8Array(wMod);
    for (let c = 0; c < wMod; c++) {
      row[c] = grid[qTop + r][qLeft + c] === darkBit ? 1 : 0;
    }
    modules.push(row);
  }
  return { size: hMod, modules };
}

export function buildQrSvgElement(qr, { quiet = 4, sizePx = 220 } = {}) {
  const ns = 'http://www.w3.org/2000/svg';
  const total = qr.size + quiet * 2;
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('viewBox', `0 0 ${total} ${total}`);
  svg.setAttribute('width', String(sizePx));
  svg.setAttribute('height', String(sizePx));
  svg.setAttribute('shape-rendering', 'crispEdges');
  svg.setAttribute('class', 'md-qr-svg');
  svg.setAttribute('role', 'img');
  svg.setAttribute('aria-label', L('二维码', 'QR Code'));

  const bg = document.createElementNS(ns, 'rect');
  bg.setAttribute('width', String(total));
  bg.setAttribute('height', String(total));
  bg.setAttribute('fill', '#FFFFFF');

  const dParts = [];
  for (let r = 0; r < qr.size; r++) {
    const row = qr.modules[r];
    let c = 0;
    while (c < qr.size) {
      if (!row[c]) {
        c++;
        continue;
      }
      const startC = c;
      while (c < qr.size && row[c]) c++;
      const runLen = c - startC;
      dParts.push(`M${startC + quiet},${r + quiet}h${runLen}v1h-${runLen}z`);
    }
  }
  const path = document.createElementNS(ns, 'path');
  path.setAttribute('fill', '#000000');
  path.setAttribute('d', dParts.join(''));
  svg.append(bg, path);
  return svg;
}

export function renderQrCodeBlock(codeText, lang = 'qr') {
  const qr = parseUnicodeQrMatrix(codeText);
  if (!qr) return null;
  const copyBtn = h('button', { type: 'button', class: 'md-copy-btn', onclick: (e) => copyText(codeText, e.currentTarget) }, L('复制代码', 'Copy'));
  const stageEl = h('div', { class: 'md-qr-stage' },
    h('div', { class: 'md-qr-card' }, buildQrSvgElement(qr)));
  const rawEl = h('pre', { class: 'md-code-pre md-qr-raw ws-hidden' }, codeText);
  let showingRaw = false;
  const toggleBtn = h('button', {
    type: 'button',
    class: 'md-copy-btn',
    onclick: () => {
      showingRaw = !showingRaw;
      stageEl.classList.toggle('ws-hidden', showingRaw);
      rawEl.classList.toggle('ws-hidden', !showingRaw);
      toggleBtn.textContent = showingRaw ? L('查看二维码', 'QR View') : L('查看文本', 'Raw Text');
    },
  }, L('查看文本', 'Raw Text'));
  return h('div', { class: 'md-code-wrap md-qr-wrap' },
    h('div', { class: 'md-code-head' },
      span('md-code-lang', lang && lang !== 'text' && lang !== 'code' ? lang : 'qr'),
      h('div', { class: 'row-nowrap', style: 'gap:6px' }, toggleBtn, copyBtn)),
    h('div', { class: 'md-code-body' }, stageEl, rawEl));
}

export function renderCodeBlock(lang, codeText) {
  const qrBlock = renderQrCodeBlock(codeText, lang);
  if (qrBlock) return qrBlock;
  const lineCount = codeText ? codeText.split('\n').length : 0;
  const collapsible = lineCount > CODE_COLLAPSE_LINES;
  const copyBtn = h('button', { type: 'button', class: 'md-copy-btn', onclick: (e) => copyText(codeText, e.currentTarget) }, L('复制代码', 'Copy'));
  const wrap = h('div', { class: `md-code-wrap${collapsible ? ' is-collapsed' : ''}` },
    h('div', { class: 'md-code-head' }, span('md-code-lang', lang || 'code'), copyBtn),
    h('div', { class: 'md-code-body' }, h('pre', { class: 'md-code-pre' }, codeText)));
  if (collapsible) {
    const toggleBtn = h('button', {
      type: 'button',
      class: 'md-code-expand',
      onclick: () => {
        const collapsed = wrap.classList.toggle('is-collapsed');
        toggleBtn.textContent = collapsed ? L(`展开全部代码（共 ${lineCount} 行）`, `Show all code (${lineCount} lines)`) : L('收起代码', 'Collapse code');
      },
    }, L(`展开全部代码（共 ${lineCount} 行）`, `Show all code (${lineCount} lines)`));
    wrap.appendChild(toggleBtn);
  }
  return wrap;
}

export function renderMarkdown(src, opts = null) {
  const root = h('div', { class: 'md-body' });
  const lines = String(src || '').replace(/\r\n?/g, '\n').split('\n');
  let i = 0;
  let para = [];
  let canHighlightSlash = Boolean(opts?.slashCommand);
  const flushPara = () => {
    if (!para.length) return;
    const kids = [];
    para.forEach((ln, idx) => {
      if (idx > 0) kids.push(h('br'));
      if (idx === 0 && canHighlightSlash && root.childNodes.length === 0) {
        canHighlightSlash = false;
        const slash = parseLeadingSlashToken(ln);
        if (slash) {
          if (slash.lead) kids.push(slash.lead);
          kids.push(h('span', { class: 'msg-slash-cmd', 'data-cmd': slash.cmd }, slash.cmd));
          if (slash.rest) kids.push(...renderInlineMd(slash.rest, 0, false, null, opts));
          return;
        }
      }
      kids.push(...renderInlineMd(ln, 0, false, null, opts));
    });
    canHighlightSlash = false;
    const isMixedOrMultiImg = kids.some((k) => (typeof k === 'string' && k.trim()) || (k?.nodeType === 1 && k.tagName !== 'IMG'))
      || kids.filter((k) => k?.nodeType === 1 && k.tagName === 'IMG').length > 1;
    if (isMixedOrMultiImg) {
      for (const k of kids) {
        if (k?.nodeType === 1 && k.tagName === 'IMG') k.classList.add('md-img-inline');
      }
    }
    root.appendChild(h('p', null, kids));
    para = [];
  };
  while (i < lines.length) {
    const line = lines[i];
    const fence = line.match(/^\s*(`{3,})([^`]*)$/);
    if (fence) {
      flushPara();
      const fenceLen = fence[1].length;
      const lang = (fence[2] || '').trim();
      const buf = [];
      i++;
      while (i < lines.length && !isClosingFence(lines[i], fenceLen)) {
        buf.push(lines[i]);
        i++;
      }
      if (i < lines.length) i++;
      const codeText = buf.join('\n');
      const langLower = lang.toLowerCase();
      if ((langLower === 'math' || langLower === 'katex' || ((langLower === 'latex' || langLower === 'tex') && !isLikelyLatexDocument(codeText))) && codeText.trim()) {
        root.appendChild(renderMathNode(codeText, true));
      } else {
        root.appendChild(renderCodeBlock(lang, codeText));
      }
      continue;
    }
    if (/^[█▀▄ \u00a0]+$/.test(line) && /[█▀▄]/.test(line)) {
      let qEnd = i;
      while (qEnd < lines.length && (/^[█▀▄ \u00a0]+$/.test(lines[qEnd]) || !lines[qEnd].trim())) {
        if (!lines[qEnd].trim() && qEnd > i) break;
        qEnd++;
      }
      const qrCandidate = lines.slice(i, qEnd).join('\n');
      const qrBlock = qEnd - i >= 10 ? renderQrCodeBlock(qrCandidate, 'qr') : null;
      if (qrBlock) {
        flushPara();
        root.appendChild(qrBlock);
        i = qEnd;
        continue;
      }
    }
    if (!line.trim()) {
      flushPara();
      i++;
      continue;
    }
    const firstCh = line.trimStart()[0];
    if (firstCh === '$') {
      const singleDollarBlock = line.match(/^\s*\$\$(.+?)\$\$\s*$/);
      if (singleDollarBlock && singleDollarBlock[1].trim() && !singleDollarBlock[1].includes('$$')) {
        flushPara();
        root.appendChild(renderMathNode(singleDollarBlock[1].trim(), true));
        i++;
        continue;
      }
      const openDollarBlock = line.match(/^\s*\$\$(.*)$/);
      if (openDollarBlock && !openDollarBlock[1].includes('$$')) {
        let closeRow = -1;
        let closeHead = '';
        for (let k = i + 1; k < lines.length; k++) {
          const cm = lines[k].match(/^(.*?)(?<!\\)\$\$\s*$/);
          if (cm) {
            closeRow = k;
            closeHead = cm[1];
            break;
          }
        }
        if (closeRow >= 0) {
          const tex = [openDollarBlock[1], ...lines.slice(i + 1, closeRow), closeHead].join('\n').trim();
          if (tex) {
            flushPara();
            root.appendChild(renderMathNode(tex, true));
            i = closeRow + 1;
            continue;
          }
        }
      }
    }
    if (firstCh === '\\') {
      const singleBracketBlock = line.match(/^\s*\\\[(.+?)\\\]\s*$/);
      if (singleBracketBlock && singleBracketBlock[1].trim() && !/^\d{1,3}$/.test(singleBracketBlock[1].trim())) {
        flushPara();
        root.appendChild(renderMathNode(singleBracketBlock[1].trim(), true));
        i++;
        continue;
      }
      const openBracketBlock = line.match(/^\s*\\\[\s*(.*)$/);
      if (openBracketBlock && !openBracketBlock[1].includes('\\]')) {
        let closeRow = -1;
        let closeHead = '';
        for (let k = i + 1; k < lines.length; k++) {
          const cm = lines[k].match(/^(.*?)\\\]\s*$/);
          if (cm && !cm[1].endsWith('\\')) {
            closeRow = k;
            closeHead = cm[1];
            break;
          }
        }
        if (closeRow >= 0) {
          const tex = [openBracketBlock[1], ...lines.slice(i + 1, closeRow), closeHead].join('\n').trim();
          if (tex) {
            flushPara();
            root.appendChild(renderMathNode(tex, true));
            i = closeRow + 1;
            continue;
          }
        }
      }
      const beginEnvMatch = line.match(
        /^\s*\\begin\{(equation\*?|align\*?|aligned|alignat\*?|gather\*?|gathered|cases|dcases|rcases|pmatrix|bmatrix|Bmatrix|vmatrix|Vmatrix|matrix|smallmatrix|split|multline\*?|array|subarray|CD)\}(.*)$/,
      );
      if (beginEnvMatch) {
        const envName = beginEnvMatch[1];
        const escapedEnv = envName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
        const openRe = new RegExp(`\\\\begin\\{${escapedEnv}\\}`, 'g');
        const closeRe = new RegExp(`\\\\end\\{${escapedEnv}\\}`, 'g');
        let envDepth = (line.match(openRe) || []).length - (line.match(closeRe) || []).length;
        let endRow = i;
        while (envDepth > 0 && endRow + 1 < lines.length) {
          endRow++;
          envDepth += (lines[endRow].match(openRe) || []).length;
          envDepth -= (lines[endRow].match(closeRe) || []).length;
        }
        if (envDepth <= 0) {
          flushPara();
          const tex = lines.slice(i, endRow + 1).join('\n').trim();
          root.appendChild(renderMathNode(tex, true));
          i = endRow + 1;
          continue;
        }
      }
    }
    if (opts?.docMode && firstCh === '<') {
      const singleAlign = line.match(/^\s*<(p|div)\s+align=["']?(center|right|left)["']?\s*>(.*)<\/\1>\s*$/i);
      if (singleAlign) {
        flushPara();
        const innerMd = renderMarkdown(singleAlign[3].trim(), { ...opts, headings: null });
        root.appendChild(h('div', { class: `md-align-${singleAlign[2].toLowerCase()}` }, ...innerMd.childNodes));
        i++;
        continue;
      }
      const openAlign = line.match(/^\s*<(p|div)\s+align=["']?(center|right|left)["']?\s*>\s*$/i);
      if (openAlign) {
        const closeTagRe = new RegExp(`^\\s*</${openAlign[1]}>\\s*$`, 'i');
        let closeRow = -1;
        const limit = Math.min(lines.length, i + 25);
        for (let k = i + 1; k < limit; k++) {
          if (closeTagRe.test(lines[k])) {
            closeRow = k;
            break;
          }
        }
        if (closeRow >= 0) {
          flushPara();
          const innerSrc = lines.slice(i + 1, closeRow).join('\n').trim();
          const innerMd = renderMarkdown(innerSrc, { ...opts, headings: null });
          root.appendChild(h('div', { class: `md-align-${openAlign[2].toLowerCase()}` }, ...innerMd.childNodes));
          i = closeRow + 1;
          continue;
        }
      }
    }
    if ((firstCh === '-' || firstCh === '*' || firstCh === '_' || firstCh === '<')
      && /^\s*(?:---+|\*\*\*+|___+|<hr\s*\/?>)\s*$/i.test(line)) {
      flushPara();
      root.appendChild(h('hr', { class: 'md-hr' }));
      i++;
      continue;
    }
    const hd = firstCh === '#' ? line.match(/^\s*(#{1,6})\s+(.*)$/) : null;
    if (hd) {
      flushPara();
      const lvl = hd[1].length;
      const headingTag = opts?.docMode ? `h${lvl}` : `h${Math.min(lvl + 2, 6)}`;
      const hid = Array.isArray(opts?.headings) ? `md-h-${opts.headings.length}` : null;
      const hEl = h(headingTag, { class: `md-h${lvl}`, id: hid }, renderInlineMd(hd[2].trim(), 0, false, null, opts));
      if (Array.isArray(opts?.headings)) {
        opts.headings.push({ id: hid, level: lvl, text: hEl.textContent.trim() });
      }
      root.appendChild(hEl);
      i++;
      continue;
    }
    if (line.includes('|') && i + 1 < lines.length && isTableSep(lines[i + 1])) {
      flushPara();
      const headers = splitTableRow(line);
      const aligns = tableAligns(lines[i + 1]);
      i += 2;
      const bodyRows = [];
      while (i < lines.length && lines[i].includes('|') && lines[i].trim()) {
        bodyRows.push(splitTableRow(lines[i]));
        i++;
      }
      const tbl = h('div', { class: 'md-table-wrap' }, h('table', { class: 'md-table' },
        h('thead', null, h('tr', null, headers.map((cell, ci) => h('th', { style: aligns[ci] !== 'left' ? `text-align:${aligns[ci]}` : null }, renderInlineMd(cell, 0, false, null, opts))))),
        h('tbody', null, bodyRows.map((row) => h('tr', null, headers.map((_, ci) => h('td', { style: aligns[ci] !== 'left' ? `text-align:${aligns[ci]}` : null }, renderInlineMd(row[ci] ?? '', 0, false, null, opts))))))));
      root.appendChild(tbl);
      continue;
    }
    if (firstCh === '>' && /^\s*>\s?/.test(line)) {
      flushPara();
      const qLines = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) {
        qLines.push(lines[i].replace(/^\s*>\s?/, ''));
        i++;
      }
      root.appendChild(h('blockquote', { class: 'md-quote' }, renderMarkdown(qLines.join('\n'), opts)));
      continue;
    }
    const listMatch = (firstCh === '-' || firstCh === '*' || firstCh === '+' || (firstCh >= '0' && firstCh <= '9'))
      ? line.match(/^(\s*)(?:([-*+])|(\d+)\.)\s+(.*)$/)
      : null;
    if (listMatch) {
      flushPara();
      const baseIndent = listMatch[1].length;
      const ordered = !!listMatch[3];
      const topList = h(ordered ? 'ol' : 'ul', { class: 'md-list' });
      let lastLi = null;
      let lastActiveLi = null;
      let subList = null;
      let subOrdered = null;
      const isNonListBlockLine = (ln) => (
        /^\s*`{3,}/.test(ln)
        || /^\s*(?:---+|\*\*\*+|___+|<hr\s*\/?>)\s*$/i.test(ln)
        || /^\s*#{1,6}\s+/.test(ln)
        || /^\s*>\s?/.test(ln)
        || (ln.includes('|') && isTableSep(ln))
      );
      while (i < lines.length) {
        if (!lines[i].trim()) {
          let k = i + 1;
          while (k < lines.length && !lines[k].trim()) k++;
          if (k >= lines.length) break;
          const peekM = lines[k].match(/^(\s*)(?:([-*+])|(\d+)\.)\s+(.*)$/);
          if (peekM) {
            const pInd = peekM[1].length;
            const pOrd = !!peekM[3];
            if ((pInd >= baseIndent + 2 && lastLi) || pOrd === ordered) {
              i = k;
              continue;
            }
          } else {
            const pInd = lines[k].match(/^(\s*)/)[1].length;
            if (lastActiveLi && pInd >= baseIndent + 2 && !isNonListBlockLine(lines[k])) {
              i = k;
              continue;
            }
          }
          break;
        }
        const m = lines[i].match(/^(\s*)(?:([-*+])|(\d+)\.)\s+(.*)$/);
        if (m) {
          const ind = m[1].length;
          const isOrd = !!m[3];
          if (ind >= baseIndent + 2 && lastLi) {
            if (!subList || subOrdered !== isOrd) {
              subList = h(isOrd ? 'ol' : 'ul', { class: 'md-list' });
              subOrdered = isOrd;
              lastLi.appendChild(subList);
            }
            const subLi = h('li', null, renderInlineMd(m[4], 0, false, null, opts));
            subList.appendChild(subLi);
            lastActiveLi = subLi;
          } else if (isOrd === ordered) {
            subList = null;
            lastLi = h('li', null, renderInlineMd(m[4], 0, false, null, opts));
            topList.appendChild(lastLi);
            lastActiveLi = lastLi;
          } else {
            break;
          }
          i++;
          continue;
        }
        const contIndent = lines[i].match(/^(\s*)/)[1].length;
        if (lastActiveLi && contIndent >= baseIndent + 2 && !isNonListBlockLine(lines[i])) {
          lastActiveLi.appendChild(h('br'));
          for (const nd of renderInlineMd(lines[i].trim(), 0, false, null, opts)) {
            lastActiveLi.appendChild(typeof nd === 'string' ? document.createTextNode(nd) : nd);
          }
          i++;
          continue;
        }
        break;
      }
      root.appendChild(topList);
      continue;
    }
    para.push(line.trim());
    i++;
  }
  flushPara();
  return root;
}

export const mdProse = renderMarkdown;
