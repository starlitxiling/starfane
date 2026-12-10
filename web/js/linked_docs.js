// starfane web console — conversation-pinned multi-provider linked document extractor & link cards
import { h, span, toast } from './dom.js';
import { L, getLang } from './i18n.js';
import { S, pvKeyOf } from './store.js';

const SVG_NS = 'http://www.w3.org/2000/svg';
const MAX_LINKED_DOCS = 20;
const msgDocsCache = new WeakMap();
const FEISHU_BLOCKED_HOSTS = new Set(['accounts', 'open', 'passport', 'login', 'applink', 'sf3-cn', 'lf3-cn']);
const YUQUE_BLOCKED_HOSTS = new Set(['accounts', 'passport', 'cdn', 'open']);
const NOTION_SKIP_PREFIXES = new Set([
  'login', 'signup', 'product', 'pricing', 'enterprise', 'about',
  'help', 'templates', 'integrations', 'blog', 'customers', 'security',
]);
const YUQUE_SKIP_ORGS = new Set([
  'login', 'register', 'dashboard', 'explore', 'settings',
  'about', 'help', 'api', 'r', 'attachments',
]);

const GENERIC_LABELS = new Set([
  '链接', '文档', '飞书文档', '文档链接', '飞书文档链接', '云文档', '云文档链接',
  '文档地址', '文档网址', '链接地址', '访问地址', '访问链接', '在线地址', '在线链接',
  '飞书链接', '飞书地址', '原文', '原文链接', '原链接', '原文档', '源文档',
  '参考文档', '参考链接', '相关文档', '目标文档', '文档入口', '入口链接',
  '此文档', '该文档', '地址', '网址',
  '表格', '飞书表格', '多维表', '多维表格', '知识库', '目录', '文件夹', '云文件', '画板', '幻灯片', '妙记',
  '腾讯文档', '企微文档', '企微', '钉钉文档', '钉钉', '飞书', '语雀',
  '这里', '点此查看', '查看文档', '打开文档',
  'link', 'url', 'doc', 'docs', 'document', 'doc url', 'document url',
  'doc link', 'document link', 'feishu link', 'lark link',
  'notion', 'yuque', 'google', 'confluence', 'google doc', 'google docs',
  'sheet', 'sheets', 'wiki', 'folder', 'base', 'board', 'slides',
  'feishu', 'lark', 'here',
]);

const FEISHU_PREFIX_MAP = new Map([
  ['docx', ['doc', 'docx']],
  ['docs', ['doc', 'docs']],
  ['wiki', ['wiki', 'wiki']],
  ['sheets', ['sheet', 'sheets']],
  ['base', ['base', 'base']],
  ['bitable', ['base', 'base']],
  ['mindnotes', ['mindnote', 'mindnotes']],
  ['slides', ['slides', 'slides']],
  ['board', ['board', 'board']],
  ['minutes', ['minutes', 'minutes']],
  ['file', ['file', 'file']],
]);

const TENCENT_PREFIX_MAP = new Map([
  ['doc', ['doc', 'doc']],
  ['sheet', ['sheet', 'sheet']],
  ['slide', ['slides', 'slide']],
  ['form', ['base', 'form']],
  ['smartsheet', ['base', 'smartsheet']],
  ['mind', ['mindnote', 'mind']],
  ['flowchart', ['board', 'flowchart']],
  ['pdf', ['file', 'pdf']],
  ['file', ['file', 'file']],
]);

const sessionDocsCache = new Map();

function makeSvg(size, children) {
  const el = document.createElementNS(SVG_NS, 'svg');
  el.setAttribute('width', String(size));
  el.setAttribute('height', String(size));
  el.setAttribute('viewBox', '0 0 16 16');
  el.setAttribute('fill', 'none');
  el.setAttribute('aria-hidden', 'true');
  for (const [tag, attrs] of children) {
    const node = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs)) {
      if (v != null) node.setAttribute(k, String(v));
    }
    el.appendChild(node);
  }
  return el;
}

export function linkedDocIconSvg(kind, size = 14) {
  if (kind === 'sheet' || kind === 'sheets' || kind === 'base') {
    return makeSvg(size, [
      ['rect', { x: 2.2, y: 2.2, width: 11.6, height: 11.6, rx: 2, stroke: 'currentColor', 'stroke-width': 1.4 }],
      ['path', { d: 'M2.2 6.2H13.8M6.6 6.2V13.8', stroke: 'currentColor', 'stroke-width': 1.3 }],
    ]);
  }
  if (kind === 'wiki') {
    return makeSvg(size, [
      ['path', { d: 'M3 2.8A1.5 1.5 0 0 1 4.5 1.5H13V13.2H4.5A1.5 1.5 0 0 0 3 14.5V2.8Z', stroke: 'currentColor', 'stroke-width': 1.35, 'stroke-linejoin': 'round' }],
      ['path', { d: 'M6 4.8H10.5M6 7.4H10.5M3 13H13', stroke: 'currentColor', 'stroke-width': 1.3, 'stroke-linecap': 'round' }],
    ]);
  }
  if (kind === 'board' || kind === 'slides' || kind === 'mindnote' || kind === 'mindnotes') {
    return makeSvg(size, [
      ['rect', { x: 2, y: 2.5, width: 12, height: 9, rx: 1.8, stroke: 'currentColor', 'stroke-width': 1.4 }],
      ['path', { d: 'M5.2 13.8L8 11.5L10.8 13.8', stroke: 'currentColor', 'stroke-width': 1.35, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' }],
    ]);
  }
  return makeSvg(size, [
    ['path', { d: 'M4 1.8H9.6L12.6 4.8V13.4A1 1 0 0 1 11.6 14.4H4A1 1 0 0 1 3 13.4V2.8A1 1 0 0 1 4 1.8Z', stroke: 'currentColor', 'stroke-width': 1.4, 'stroke-linejoin': 'round' }],
    ['path', { d: 'M9.2 1.9V5.1H12.4M5.4 8H10.4M5.4 10.6H8.8', stroke: 'currentColor', 'stroke-width': 1.3, 'stroke-linecap': 'round' }],
  ]);
}

export function docsStackIconSvg(size = 14) {
  return makeSvg(size, [
    ['path', { d: 'M3 4.2H9.6L12 6.6V13.2A1 1 0 0 1 11 14.2H3A1 1 0 0 1 2 13.2V5.2A1 1 0 0 1 3 4.2Z', stroke: 'currentColor', 'stroke-width': 1.35, 'stroke-linejoin': 'round' }],
    ['path', { d: 'M5 2H11.4L13.8 4.4V11', stroke: 'currentColor', 'stroke-width': 1.3, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' }],
    ['path', { d: 'M4.4 8.6H9.4M4.4 11H7.8', stroke: 'currentColor', 'stroke-width': 1.25, 'stroke-linecap': 'round' }],
  ]);
}

export function externalArrowSvg(size = 12) {
  return makeSvg(size, [
    ['path', { d: 'M4.5 11.5L11.5 4.5M6.2 4.5H11.5V9.8', stroke: 'currentColor', 'stroke-width': 1.45, 'stroke-linecap': 'round', 'stroke-linejoin': 'round' }],
  ]);
}

export function copyLinkSvg(size = 12) {
  return makeSvg(size, [
    ['rect', { x: 5.2, y: 5.2, width: 8.2, height: 8.2, rx: 1.5, stroke: 'currentColor', 'stroke-width': 1.35 }],
    ['path', { d: 'M10.4 5.2V3.6A1.3 1.3 0 0 0 9.1 2.3H3.6A1.3 1.3 0 0 0 2.3 3.6V9.1A1.3 1.3 0 0 0 3.6 10.4H5.2', stroke: 'currentColor', 'stroke-width': 1.35, 'stroke-linecap': 'round' }],
  ]);
}

function kindShortLabel(kind) {
  switch (kind) {
    case 'wiki': return L('知识库', 'Wiki');
    case 'sheet':
    case 'sheets': return L('表格', 'Sheet');
    case 'base': return L('多维表', 'Base');
    case 'mindnote':
    case 'mindnotes': return L('脑图', 'MindNote');
    case 'slides': return L('幻灯片', 'Slides');
    case 'board': return L('画板', 'Board');
    case 'minutes': return L('妙记', 'Minutes');
    case 'folder': return L('目录', 'Folder');
    case 'file': return L('文件', 'File');
    default: return L('文档', 'Doc');
  }
}

function kindToneCls(kind) {
  switch (kind) {
    case 'wiki': return 'dt-wiki';
    case 'sheet':
    case 'sheets': return 'dt-sheet';
    case 'base': return 'dt-base';
    case 'mindnote':
    case 'mindnotes':
    case 'slides': return 'dt-slides';
    case 'board': return 'dt-board';
    case 'minutes': return 'dt-minutes';
    case 'folder':
    case 'file': return 'dt-file';
    default: return 'dt-doc';
  }
}

export function linkedDocMeta(doc) {
  const provider = String(doc?.provider || 'feishu').toLowerCase();
  const kind = String(doc?.kind || 'doc').toLowerCase();
  const cls = kindToneCls(kind);
  const kShort = kindShortLabel(kind);
  if (doc?.provider_label) {
    const pLbl = String(doc.provider_label);
    return { label: `${pLbl} · ${kShort}`, shortLabel: pLbl, cls };
  }
  switch (provider) {
    case 'feishu': {
      const p = L('飞书', 'Feishu');
      return { label: `${p} · ${kShort}`, shortLabel: kind === 'doc' || kind === 'docx' ? L('飞书文档', 'Feishu Doc') : `${p}${kShort}`, cls };
    }
    case 'tencent': {
      const isWecom = String(doc?.url || '').includes('doc.weixin.qq.com');
      const p = isWecom ? L('企微文档', 'WeCom Doc') : L('腾讯文档', 'QQ Docs');
      return { label: `${p} · ${kShort}`, shortLabel: p, cls };
    }
    case 'dingtalk': {
      const p = L('钉钉文档', 'DingTalk');
      return { label: `${p} · ${kShort}`, shortLabel: p, cls };
    }
    case 'notion':
      return { label: L('Notion 文档', 'Notion'), shortLabel: 'Notion', cls: 'dt-notion' };
    case 'yuque':
      return { label: L('语雀知识库', 'Yuque Wiki'), shortLabel: L('语雀', 'Yuque'), cls: 'dt-sheet' };
    case 'google': {
      const p = L('Google 文档', 'Google Docs');
      return { label: `${p} · ${kShort}`, shortLabel: 'Google', cls };
    }
    case 'confluence':
      return { label: 'Confluence Wiki', shortLabel: 'Confluence', cls: 'dt-wiki' };
    default:
      return { label: kShort, shortLabel: kShort, cls };
  }
}

function isValidAsciiToken(tok, minLen, maxLen) {
  return typeof tok === 'string' && tok.length >= minLen && tok.length <= maxLen && /^[A-Za-z0-9_-]+$/.test(tok);
}

function decodeSlug(raw) {
  try {
    return decodeURIComponent(String(raw || '').replace(/[-_]/g, ' '));
  } catch {
    return String(raw || '').replace(/[-_]/g, ' ');
  }
}

function matchFeishuUrl(host, segs) {
  const first = host.split('.')[0] || '';
  if (FEISHU_BLOCKED_HOSTS.has(first)) return null;
  if (!['feishu.cn', 'larkoffice.com', 'larksuite.com'].some((d) => host === d || host.endsWith(`.${d}`))) return null;
  let kind = null;
  let canonPrefix = null;
  let token = null;
  if (segs.length >= 2 && FEISHU_PREFIX_MAP.has(segs[0])) {
    if (segs[0] === 'wiki' && ['settings', 'space', 'spaces'].includes(segs[1])) return null;
    [kind, canonPrefix] = FEISHU_PREFIX_MAP.get(segs[0]);
    token = segs[1];
  } else if (segs.length >= 3 && segs[0] === 'drive' && segs[1] === 'folder') {
    kind = 'folder';
    canonPrefix = 'drive/folder';
    token = segs[2];
  } else {
    return null;
  }
  if (!isValidAsciiToken(token, 8, 64)) return null;
  return { url: `https://${host}/${canonPrefix}/${token}`, provider: 'feishu', provider_label: null, kind, host, token, urlTitle: null };
}

function matchTencentUrl(host, segs) {
  if (host !== 'docs.qq.com' && host !== 'doc.weixin.qq.com') return null;
  let kind = null;
  let canonPrefix = null;
  let token = null;
  if (segs.length >= 2 && TENCENT_PREFIX_MAP.has(segs[0])) {
    [kind, canonPrefix] = TENCENT_PREFIX_MAP.get(segs[0]);
    token = segs[1];
  } else if (segs.length >= 4 && segs[0] === 'desktop' && segs[1] === 'mydoc' && segs[2] === 'folder') {
    kind = 'folder';
    canonPrefix = 'desktop/mydoc/folder';
    token = segs[3];
  } else {
    return null;
  }
  if (['index', 'home', 'login', 'desktop'].includes(token) || !isValidAsciiToken(token, 6, 80)) return null;
  return { url: `https://${host}/${canonPrefix}/${token}`, provider: 'tencent', provider_label: null, kind, host, token, urlTitle: null };
}

function matchDingTalkUrl(host, segs) {
  if (host !== 'alidocs.dingtalk.com' && host !== 'docs.dingtalk.com') return null;
  let kind = null;
  let canonPrefix = null;
  let token = null;
  if (segs.length >= 3 && segs[0] === 'i' && (segs[1] === 'nodes' || segs[1] === 'p')) {
    kind = 'doc';
    canonPrefix = `i/${segs[1]}`;
    token = segs[2];
  } else if (segs.length >= 2 && (segs[0] === 'document' || segs[0] === 'sheet')) {
    kind = segs[0] === 'sheet' ? 'sheet' : 'doc';
    canonPrefix = segs[0];
    token = segs[1];
  } else if (segs.length >= 3 && segs[0] === 'i' && segs[1] === 'spaces') {
    kind = 'wiki';
    canonPrefix = 'i/spaces';
    token = segs[2];
  } else {
    return null;
  }
  if (!isValidAsciiToken(token, 6, 80)) return null;
  return { url: `https://${host}/${canonPrefix}/${token}`, provider: 'dingtalk', provider_label: null, kind, host, token, urlTitle: null };
}

function matchNotionUrl(host, segs) {
  if (host !== 'notion.so' && host !== 'www.notion.so' && !host.endsWith('.notion.site')) return null;
  if (!segs.length || NOTION_SKIP_PREFIXES.has(segs[0].toLowerCase())) return null;
  for (let i = segs.length - 1; i >= 0; i--) {
    const seg = segs[i];
    if (/^[0-9a-f]{32}$/i.test(seg)) {
      const hex32 = seg.toLowerCase();
      return { url: `https://${host}/${segs.slice(0, i + 1).join('/')}`, provider: 'notion', provider_label: null, kind: 'doc', host, token: hex32, urlTitle: null };
    }
    const m = /^(.+)-([0-9a-f]{32})$/i.exec(seg);
    if (m) {
      const hex32 = m[2].toLowerCase();
      const urlTitle = cleanExtractedTitle(decodeSlug(m[1]), 80);
      return { url: `https://${host}/${segs.slice(0, i + 1).join('/')}`, provider: 'notion', provider_label: null, kind: 'doc', host, token: hex32, urlTitle };
    }
  }
  return null;
}

function matchYuqueUrl(host, segs) {
  const first = host.split('.')[0] || '';
  if (YUQUE_BLOCKED_HOSTS.has(first)) return null;
  if (host !== 'yuque.com' && host !== 'www.yuque.com' && !host.endsWith('.yuque.com')) return null;
  if (segs.length < 3) return null;
  const [org, book, slug] = segs;
  if (YUQUE_SKIP_ORGS.has(org.toLowerCase()) || ['settings', 'members', 'dashboard'].includes(book) || ['edit', 'settings'].includes(slug)) return null;
  if (![org, book, slug].every((x) => x.length <= 96 && /^[A-Za-z0-9._-]+$/.test(x))) return null;
  return {
    url: `https://${host}/${org}/${book}/${slug}`,
    provider: 'yuque',
    provider_label: null,
    kind: 'wiki',
    host,
    token: `${org}/${book}/${slug}`,
    urlTitle: cleanExtractedTitle(`${book}/${slug}`, 80),
  };
}

function matchGoogleUrl(host, segs) {
  if (host !== 'docs.google.com' && host !== 'drive.google.com') return null;
  let body = segs;
  if (segs.length >= 3 && segs[0] === 'u' && /^\d+$/.test(segs[1])) {
    body = segs.slice(2);
  } else if (segs.length >= 4 && segs[1] === 'u' && /^\d+$/.test(segs[2])) {
    body = [segs[0], ...segs.slice(3)];
  }
  let kind = null;
  let canonPrefix = null;
  let token = null;
  if (host === 'docs.google.com' && body.length >= 3 && body[1] === 'd') {
    const typeMap = { document: 'doc', spreadsheets: 'sheet', presentation: 'slides', forms: 'base', drawings: 'board' };
    if (typeMap[body[0]]) {
      kind = typeMap[body[0]];
      if (body[2] === 'e' && body[3]) {
        canonPrefix = `${body[0]}/d/e`;
        token = body[3];
      } else {
        canonPrefix = `${body[0]}/d`;
        token = body[2];
      }
    }
  } else if (host === 'drive.google.com') {
    if (body.length >= 3 && body[0] === 'drive' && body[1] === 'folders') {
      kind = 'folder';
      canonPrefix = 'drive/folders';
      token = body[2];
    } else if (body.length >= 3 && body[0] === 'file' && body[1] === 'd') {
      kind = 'file';
      canonPrefix = 'file/d';
      token = body[2];
    }
  }
  if (!kind || !isValidAsciiToken(token, 12, 120)) return null;
  return { url: `https://${host}/${canonPrefix}/${token}`, provider: 'google', provider_label: null, kind, host, token, urlTitle: null };
}

function matchConfluenceUrl(host, segs) {
  if (!host.endsWith('.atlassian.net')) return null;
  if (segs.length >= 5 && segs[0] === 'wiki' && segs[1] === 'spaces' && segs[3] === 'pages' && /^\d{4,}$/.test(segs[4])) {
    const space = segs[2];
    const pageId = segs[4];
    const slug = segs[5] || '';
    const url = slug ? `https://${host}/wiki/spaces/${space}/pages/${pageId}/${slug}` : `https://${host}/wiki/spaces/${space}/pages/${pageId}`;
    const urlTitle = (slug ? cleanExtractedTitle(decodeSlug(slug.replace(/\+/g, ' ')), 80) : null) || cleanExtractedTitle(space, 80);
    return { url, provider: 'confluence', provider_label: null, kind: 'wiki', host, token: pageId, urlTitle };
  }
  if (segs.length >= 3 && segs[0] === 'wiki' && segs[1] === 'x' && isValidAsciiToken(segs[2], 4, 40)) {
    return { url: `https://${host}/wiki/x/${segs[2]}`, provider: 'confluence', provider_label: null, kind: 'wiki', host, token: segs[2], urlTitle: null };
  }
  return null;
}

function matchDocUrl(host, segs) {
  return (
    matchFeishuUrl(host, segs)
    || matchTencentUrl(host, segs)
    || matchDingTalkUrl(host, segs)
    || matchNotionUrl(host, segs)
    || matchYuqueUrl(host, segs)
    || matchGoogleUrl(host, segs)
    || matchConfluenceUrl(host, segs)
  );
}

function looksLikeUrl(s) {
  const low = String(s || '').trim().toLowerCase();
  return low.startsWith('http://') || low.startsWith('https://') || low.includes('://');
}

function cleanExtractedTitle(raw, maxChars = 80) {
  if (!raw) return null;
  let s = String(raw)
    .replace(/[\r\n\t]+/g, ' ')
    .trim()
    .replace(/^[*_`"'“”《》]+|[*_`"'“”《》]+$/g, '')
    .trim()
    .replace(/\s{2,}/g, ' ');
  if (!s || looksLikeUrl(s) || GENERIC_LABELS.has(s.toLowerCase())) return null;
  const chars = [...s];
  if (chars.length > maxChars) s = `${chars.slice(0, Math.max(1, maxChars - 1)).join('')}…`;
  return s;
}

function isGenericPromptPhrase(s) {
  const t = String(s || '').trim();
  return (
    t.includes('看下') || t.includes('看看') || t.includes('打开')
    || t.startsWith('还有') || t.startsWith('请') || t.startsWith('帮我') || t.startsWith('这个')
    || ['如下', '见', '详见', '参考', '地址', '链接', 'url'].includes(t)
  );
}

function extractTitleNear(text, startIdx) {
  const lineStart = text.lastIndexOf('\n', startIdx - 1) + 1;
  const before = text.slice(lineStart, startIdx);
  const mdPrefix = before.endsWith('](<') ? before.slice(0, -3) : (before.endsWith('](') ? before.slice(0, -2) : null);
  if (mdPrefix != null) {
    const openSq = mdPrefix.lastIndexOf('[');
    if (openSq >= 0) {
      const cand = mdPrefix.slice(openSq + 1);
      if (!cand.includes(']')) {
        const clean = cleanExtractedTitle(cand, 80);
        if (clean) return [clean, 2];
      }
    }
  }
  const closeG = before.lastIndexOf('》');
  if (closeG >= 0) {
    const gap = before.slice(closeG + 1);
    if ([...gap].length <= 16 && /^[\s:：\-*`\[(]*$/.test(gap)) {
      const openG = before.lastIndexOf('《', closeG - 1);
      if (openG >= 0) {
        const clean = cleanExtractedTitle(before.slice(openG + 1, closeG), 80);
        if (clean && [...clean].length >= 2 && !isGenericPromptPhrase(clean)) return [clean, 1];
      }
    }
  }
  const trimmed = before.trimEnd();
  if (trimmed.endsWith('：') || trimmed.endsWith(':')) {
    const withoutColon = trimmed.slice(0, -1);
    let cut = 0;
    for (const ch of ['|', ';', '；', '。', ',']) {
      const pos = withoutColon.lastIndexOf(ch);
      if (pos >= 0 && pos + 1 > cut) cut = pos + 1;
    }
    let seg = withoutColon.slice(cut).trim();
    for (;;) {
      const prevSeg = seg;
      seg = seg.replace(/^(?:[-*•+]\s+)+/, '').replace(/^[*_`#\s]+|[*_`#\s]+$/g, '').trim();
      if (seg === prevSeg) break;
    }
    seg = seg.replace(/^(?:飞书文档|参考文档|文档|参考)[：:]\s*/, '').trim();
    const clean = cleanExtractedTitle(seg, 80);
    if (clean) {
      const cnt = [...clean].length;
      if (cnt >= 2 && cnt <= 60 && !isGenericPromptPhrase(clean)) return [clean, 1];
    }
  }
  return null;
}

function fenceMarker(line) {
  const m = /^[ \t]*(`{3,}|~{3,})/.exec(line);
  return m ? [m[1][0], m[1].length] : null;
}

function stripFencedCodeBlocks(text) {
  const s = String(text || '');
  if (!s.includes('```') && !s.includes('~~~')) return s;
  const lines = s.split(/(?<=\n)/);
  const kept = [];
  let activeFence = null;
  for (const line of lines) {
    const cleanLine = line.replace(/\r?\n$/, '');
    if (activeFence) {
      const fm = fenceMarker(cleanLine);
      if (fm && fm[0] === activeFence[0] && fm[1] >= activeFence[1]) {
        const rest = cleanLine.replace(/^[ \t]*[`~]+/, '');
        if (!rest.trim()) activeFence = null;
      }
      continue;
    }
    const fm = fenceMarker(cleanLine);
    if (fm) {
      activeFence = fm;
      continue;
    }
    kept.push(line);
  }
  return kept.join('');
}

export function extractLinkedDocsFromText(text, turnIdx = 0) {
  if (!text || !String(text).includes('://')) return [];
  const src = stripFencedCodeBlocks(String(text));
  if (!src || !src.includes('://')) return [];
  const re = /https?:\/\/[\x21-\x7E]+/gi;
  const out = [];
  let m;
  while ((m = re.exec(src)) !== null) {
    const raw = m[0].replace(/[\s)\]>"'`<\\].*$/, '').replace(/[.,;:!?]+$/, '');
    const schemeLen = raw.toLowerCase().startsWith('https://') ? 8 : 7;
    const afterScheme = raw.slice(schemeLen);
    const sep = afterScheme.search(/[/?#]/);
    const auth = sep >= 0 ? afterScheme.slice(0, sep) : afterScheme;
    const host = auth.split(':')[0].toLowerCase();
    const pathAndQuery = sep >= 0 ? afterScheme.slice(sep) : '';
    const pathOnly = pathAndQuery.split(/[?#]/)[0] || '';
    const segs = pathOnly.split('/').filter(Boolean);
    const hit = matchDocUrl(host, segs);
    if (!hit) continue;
    const rawNear = extractTitleNear(src, m.index);
    let title = null;
    let strength = 0;
    if (rawNear && rawNear[0].toLowerCase() !== hit.token.toLowerCase()) {
      title = rawNear[0];
      strength = rawNear[1];
    } else if (hit.urlTitle && hit.urlTitle.toLowerCase() !== hit.token.toLowerCase()) {
      title = hit.urlTitle;
      strength = 0;
    }
    out.push({
      url: hit.url,
      provider: hit.provider,
      provider_label: hit.provider_label,
      host: hit.host,
      kind: hit.kind,
      token: hit.token,
      title,
      strength,
      last_turn_idx: turnIdx,
      mention_count: 1,
      resolvable: false,
    });
  }
  return out;
}

function docDedupKey(doc) {
  let host = doc.host || '';
  if (!host && doc.url) {
    try { host = new URL(doc.url).hostname.toLowerCase(); } catch { host = ''; }
  }
  return `${doc.provider || ''}|${host}|${doc.kind || ''}|${doc.token || doc.url}`;
}

export function linkedDocsSig(list) {
  if (!Array.isArray(list) || !list.length) return '';
  return list.map((d) => `${d.provider || ''}|${d.url}|${d.title || ''}|${d.last_turn_idx ?? 0}|${d.mention_count ?? 1}|${d.resolvable ? 1 : 0}`).join(';');
}

export function collectSessionLinkedDocs(session) {
  if (!session?.session_id) return { docs: [], sig: '' };
  const sid = session.session_id;
  const tr = S.transcripts.get(sid);
  const pv = session.pane ? S.previews.get(pvKeyOf(session.pane)) : null;
  const pvSig = (!tr || tr.source === 'none') && pv?.text ? (pv.hash || String(pv.text.length)) : '';
  const hasServerDocs = Boolean(tr?.hasServerLinkedDocs);
  const baseLen = Number.isFinite(tr?.linkedDocsBaseLen) ? tr.linkedDocsBaseLen : Number.MAX_SAFE_INTEGER;
  const cacheKey = `${tr?.hash || ''}|${hasServerDocs ? 1 : 0}:${tr?.linkedDocsBaseLen ?? ''}|${linkedDocsSig(tr?.linkedDocs)}|${pvSig}|${getLang()}`;
  const hit = sessionDocsCache.get(sid);
  if (hit && hit.key === cacheKey) return hit.val;

  const map = new Map();
  const mergeDoc = (doc, strength = 2, turnIdxOverride = null) => {
    if (!doc?.url || !doc?.token) return;
    const k = docDedupKey(doc);
    const docTurnIdx = turnIdxOverride !== null
      ? turnIdxOverride
      : (Number.isFinite(doc.last_turn_idx) ? doc.last_turn_idx : 0);
    const prev = map.get(k);
    if (!prev) {
      map.set(k, {
        url: doc.url,
        provider: doc.provider || 'feishu',
        provider_label: doc.provider_label || null,
        kind: doc.kind || 'doc',
        token: doc.token,
        title: doc.title || null,
        last_turn_idx: docTurnIdx,
        mention_count: Number.isFinite(doc.mention_count) ? doc.mention_count : 1,
        resolvable: Boolean(doc.resolvable),
        _strength: doc.title ? strength : 0,
      });
      return;
    }
    prev.last_turn_idx = Math.max(prev.last_turn_idx, docTurnIdx);
    prev.mention_count += Number.isFinite(doc.mention_count) ? doc.mention_count : 1;
    if (doc.resolvable) prev.resolvable = true;
    if (!prev.provider_label && doc.provider_label) prev.provider_label = doc.provider_label;
    if (doc.title && (!prev.title || strength > prev._strength)) {
      prev.title = doc.title;
      prev._strength = strength;
    }
  };

  if (Array.isArray(tr?.linkedDocs)) {
    for (const d of tr.linkedDocs) mergeDoc(d, 3);
  }
  // When server returned authoritative `linked_docs`, only scan SSE-appended turns past `linkedDocsBaseLen`
  // (never double-counting mentions or overriding server exclusions); on older Peers, scan loaded messages.
  if (Array.isArray(tr?.messages)) {
    const startSeq = Number.isFinite(tr.startSeq) ? tr.startSeq : 0;
    const lang = getLang();
    for (let i = 0; i < tr.messages.length; i++) {
      const m = tr.messages[i];
      const tIdx = startSeq + i;
      if (hasServerDocs && tIdx < baseLen) continue;
      if (m?.role === 'system' || m?.kind === 'plan') continue;
      if (m?.text) {
        let cached = msgDocsCache.get(m);
        if (!cached || cached.text !== m.text || cached.lang !== lang) {
          cached = { text: m.text, lang, docs: extractLinkedDocsFromText(m.text, 0) };
          msgDocsCache.set(m, cached);
        }
        for (const d of cached.docs) mergeDoc(d, d.strength, tIdx);
      }
    }
  }
  if (!map.size && pv?.text && (!tr || tr.source === 'none')) {
    for (const d of extractLinkedDocsFromText(pv.text, 0)) mergeDoc(d, d.strength);
  }

  const docs = [...map.values()]
    .map(({ _strength, ...rest }) => rest)
    .sort((a, b) => (b.last_turn_idx - a.last_turn_idx) || (b.mention_count - a.mention_count) || a.url.localeCompare(b.url))
    .slice(0, MAX_LINKED_DOCS);
  const val = { docs, sig: linkedDocsSig(docs) };
  sessionDocsCache.set(sid, { key: cacheKey, val });
  if (sessionDocsCache.size > 256) {
    const firstKey = sessionDocsCache.keys().next().value;
    if (firstKey) sessionDocsCache.delete(firstKey);
  }
  return val;
}

export function shortDocTitle(doc, maxChars = 24) {
  const meta = linkedDocMeta(doc);
  let raw = cleanExtractedTitle(doc?.title || '', 120);
  if (raw) {
    raw = raw.replace(/^\[(?:飞书|Lark|Feishu)\]\s*/i, '').replace(/^(?:飞书文档|文档)[：:]\s*/, '').trim();
  }
  const baseText = raw || `${meta.shortLabel} · ${String(doc?.token || '').slice(0, 6)}…`;
  const chars = [...baseText];
  if (chars.length <= maxChars) return baseText;
  return `${chars.slice(0, Math.max(1, maxChars - 1)).join('')}…`;
}

export function copyDocUrl(url) {
  if (!url) return;
  const done = () => toast(L('已复制文档链接', 'Document link copied'), 'ok');
  const fail = () => toast(L('复制失败，请手动右键复制链接', 'Copy failed; copy link from context menu'), 'warn');
  if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
    navigator.clipboard.writeText(url).then(done).catch(() => fallbackCopy(url, done, fail));
    return;
  }
  fallbackCopy(url, done, fail);
}

function fallbackCopy(text, onOk, onErr) {
  try {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.cssText = 'position:fixed;top:-9999px;left:-9999px;opacity:0';
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand('copy');
    ta.remove();
    if (ok) onOk(); else onErr();
  } catch {
    onErr();
  }
}

export function renderLinkedDocRow(doc, { variant = 'rail' } = {}) {
  const meta = linkedDocMeta(doc);
  const titleMax = variant === 'rail' ? 22 : (variant === 'pop' ? 28 : 34);
  const titleTxt = shortDocTitle(doc, titleMax);
  const hasRealTitle = Boolean(doc?.title);
  const tooltip = [doc?.title || meta.label, `${meta.label}${doc?.mention_count > 1 ? ` · ${L(`提及 ${doc.mention_count} 次`, `×${doc.mention_count}`)}` : ''}`, doc?.url].filter(Boolean).join('\n');
  const subParts = [meta.shortLabel];
  if (hasRealTitle && doc?.mention_count > 1) {
    subParts.push(`×${doc.mention_count}`);
  }
  return h('a', {
    class: `linked-doc-card is-${variant}`,
    href: doc.url,
    target: '_blank',
    rel: 'noopener noreferrer',
    title: tooltip,
  },
  h('span', { class: `linked-doc-ico ${meta.cls}` }, linkedDocIconSvg(doc.kind, 13)),
  h('span', { class: 'linked-doc-body' },
    h('span', { class: 'linked-doc-title trunc' }, titleTxt),
    (variant !== 'rail' || hasRealTitle)
      ? h('span', { class: 'linked-doc-meta' }, subParts.join(' · '))
      : null),
  h('span', { class: 'linked-doc-actions' },
    h('button', {
      type: 'button',
      class: 'linked-doc-copy',
      title: L('复制链接', 'Copy link'),
      'aria-label': L(`复制「${titleTxt}」链接`, `Copy link for ${titleTxt}`),
      onclick: (e) => {
        e.preventDefault();
        e.stopPropagation();
        copyDocUrl(doc.url);
      },
    }, copyLinkSvg(12)),
    span('linked-doc-ext', externalArrowSvg(12))));
}
