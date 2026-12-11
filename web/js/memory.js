// starfane web console — Unified Cross-Agent Memory View & Modals (SQLite FTS5)
import {
  applyMemoryImportApi,
  createMemoryApi,
  deleteMemoryApi,
  exportMemoryManagedBlockApi,
  loadMemories,
  loadSkillsInventoryApi,
  pullRemoteMemoriesApi,
  scanMemoryImportApi,
  syncLocalMemoriesApi,
  updateMemoryApi,
} from './api.js';
import { viewSkillsHub } from './skills.js';
import {
  ago,
  agentTag,
  btn,
  copyText,
  emptyState,
  errorBanner,
  h,
  skeleton,
  span,
} from './dom.js';
import { L, getLang } from './i18n.js';
import { renderMarkdown } from './markdown.js';
import { APP, S, UI, hostDisplayName, sortedHosts } from './store.js';

let searchDebounceTimer = 0;

function memoryHostMeta(rawHost) {
  const hid = String(rawHost || '').trim();
  if (!hid || hid.toLowerCase() === 'shared') {
    return {
      key: 'shared',
      cls: 'is-shared',
      label: L('☁ 跨机共享', '☁ All Hosts'),
      tip: L('中心共享记忆（starfane.db），本机与所有远端主机上的 Agent 均可统一检索', 'Shared across all hosts in starfane.db'),
    };
  }
  if (hid === 'local') {
    const name = hostDisplayName('local');
    return {
      key: 'local',
      cls: 'is-local',
      label: L(`🖥 本机 · ${name}`, `🖥 Local · ${name}`),
      tip: L(`同步或写入自本机「${name}」（点击按该机器筛选）`, `Synced or saved from local host "${name}"`),
    };
  }
  const name = hostDisplayName(hid);
  return {
    key: hid,
    cls: 'is-remote',
    label: `🌐 ${name}`,
    tip: L(`同步或写入自远端主机「${name}」(${hid})（点击按该机器筛选）`, `Synced or saved from remote host "${name}" (${hid})`),
  };
}

function formatMemorySourcePath(sourcePath, sourceHost) {
  if (!sourcePath) return '';
  let clean = String(sourcePath);
  const hid = String(sourceHost || '').trim();
  if (hid && hid !== 'local' && clean.startsWith(`${hid}:`)) {
    clean = clean.slice(hid.length + 1);
  }
  clean = clean.replace(/^\/Users\/[^/]+\//, '~/').replace(/^\/home\/[^/]+\//, '~/');
  if (hid && hid !== 'shared') {
    return `${hostDisplayName(hid)} · ${clean}`;
  }
  return clean;
}

function scopeLabel(scope) {
  return {
    global: L('全局规则', 'Global'),
    project: L('项目记忆', 'Project'),
    note: L('笔记/经验', 'Note'),
  }[scope] || String(scope || 'note');
}

function sourceLabel(src, agent, tags = []) {
  const tagSet = new Set(Array.isArray(tags) ? tags : []);
  if (src === 'import_claude') {
    return tagSet.has('global-rules')
      ? L('Claude 全局规则', 'Claude Global Rules')
      : L('Claude 自动记忆', 'Claude Auto-Memory');
  }
  if (src === 'import_codex') {
    if (tagSet.has('global-rules')) return L('Codex 全局规则', 'Codex Global Rules');
    if (tagSet.has('rollout-summary')) return L('Codex 会话摘要', 'Codex Rollout Summary');
    return L('Codex 自动归纳', 'Codex Auto-Summary');
  }
  if (src === 'import_agy') {
    if (tagSet.has('global-rules')) return L('AGY 全局规则', 'AGY Global Rules');
    if (tagSet.has('project-rule')) return L('AGY 项目规则', 'AGY Project Rule');
    return L('AGY 规则/知识', 'AGY Knowledge');
  }
  const base = {
    manual: L('手动创建', 'Manual'),
    mcp: 'MCP',
  }[src] || String(src || 'manual');
  if (src === 'mcp' && agent) return `MCP · ${String(agent).toUpperCase()}`;
  return base;
}

function triggerSearchDebounced() {
  if (searchDebounceTimer) clearTimeout(searchDebounceTimer);
  searchDebounceTimer = setTimeout(() => {
    searchDebounceTimer = 0;
    loadMemories({ silent: true });
  }, 220);
}

function openCreateMemoryModal(preset = null) {
  UI.memEditor = {
    mode: preset?.id ? 'edit' : 'create',
    id: preset?.id || '',
    scope: preset?.scope || (UI.memScope || (UI.memProject ? 'project' : 'global')),
    project: preset?.project ?? (UI.memProject || ''),
    sourceHost: preset?.source_host || (UI.memHost && UI.memHost !== 'shared' ? UI.memHost : 'shared'),
    title: preset?.title || '',
    tagsStr: Array.isArray(preset?.tags) ? preset.tags.join(', ') : '',
    content: preset?.content || '',
    pinned: Boolean(preset?.pinned),
  };
  UI.modal = 'memory-edit';
  APP.rerender();
}

async function openImportScannerModal() {
  UI.modal = 'memory-import';
  APP.rerender();
  try {
    await scanMemoryImportApi();
  } catch {
    // Error toast surfaced cleanly by act()
  }
  APP.rerender();
}

function openPullRemoteMemoryModal() {
  const remoteHosts = sortedHosts().filter((x) => x.id !== 'local');
  const defaultHost = remoteHosts.find((x) => x.status === 'online')?.id || remoteHosts[0]?.id || '';
  UI.memPullModal = {
    hostId: defaultHost,
    overwriteUpdated: false,
    report: null,
    busy: false,
    err: '',
  };
  UI.modal = 'memory-pull-remote';
  APP.rerender();
  if (defaultHost) {
    pullRemoteMemoriesApi({ host_id: defaultHost, dry_run: true });
  }
}

function openExportBlockModal() {
  UI.memExportModal = {
    hostId: 'local',
    targetFile: 'agents',
    scope: 'shared',
    report: null,
    busy: false,
    err: '',
  };
  UI.modal = 'memory-export-block';
  APP.rerender();
  exportMemoryManagedBlockApi({ host_id: 'local', target_file: 'agents', scope: 'shared', dry_run: true });
}

function resetFilters() {
  UI.memQuery = '';
  UI.memScope = '';
  UI.memProject = '';
  UI.memSource = '';
  UI.memHost = '';
  UI.memTag = '';
  UI.memShowArchived = false;
  loadMemories();
}

function parseTagsCsv(raw) {
  return String(raw || '')
    .split(/[,，\n]/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function renderMemoryCard(hit) {
  const m = hit?.memory || hit;
  if (!m?.id) return null;
  const isExpanded = UI.memExpanded.has(m.id);
  const longText = (m.content || '').length > 360 || (m.content || '').split('\n').length > 8;
  const displayContent = longText && !isExpanded
    ? `${m.content.split('\n').slice(0, 8).join('\n').slice(0, 360)}…`
    : m.content;
  const confirmDel = UI.memConfirmDeleteId === m.id;
  const hostMeta = memoryHostMeta(m.source_host);
  const hostFilterActive = UI.memHost === hostMeta.key;

  return h('article', {
    class: `card mem-card${m.pinned ? ' is-pinned' : ''}${m.archived ? ' is-archived' : ''}`,
    'data-mem-id': m.id,
  },
  h('div', { class: 'mem-card-head' },
    h('div', { class: 'mem-card-title-wrap' },
      h('div', { class: 'mem-card-badges' },
        h('button', {
          type: 'button',
          class: `mem-host-pill ${hostMeta.cls}${hostFilterActive ? ' is-active' : ''}`,
          title: hostMeta.tip,
          onclick: () => {
            UI.memHost = hostFilterActive ? '' : hostMeta.key;
            loadMemories({ silent: true });
            APP.rerender();
          },
        }, hostMeta.label),
        span(`mem-scope-pill is-${m.scope || 'note'}`, scopeLabel(m.scope)),
        m.project ? span('tag mem-proj-pill', m.project) : null,
        m.source_agent ? agentTag(m.source_agent) : null,
        span('tag mem-src-pill', sourceLabel(m.source, m.source_agent, m.tags)),
        m.pinned ? span('tag ok mem-pin-pill', L('📌 已置顶', '📌 Pinned')) : null,
        m.sync_locked && m.source_path
          ? h('span', {
            class: 'tag warn mem-lock-pill',
            title: L('已在 Starfane 手动修改，后台磁盘同步不会覆盖此条目', 'Edited in Starfane — protected from disk auto-sync overwrite'),
          }, L('🔒 手改锁定', '🔒 Edit-locked'))
          : null,
        m.archived ? span('tag muted', L('已归档', 'Archived')) : null),
      h('h3', { class: 'mem-card-title' }, m.title)),
    h('div', { class: 'mem-card-actions' },
      m.sync_locked && m.source_path
        ? btn(L('解锁跟随原文件', 'Unlock sync'), {
          cls: 'xs ghost',
          busyKey: `mem-upd:${m.id}`,
          title: L('解除手改锁定并重新跟随本机原文件自动更新', 'Unlock and resume syncing updates from the local file'),
          onclick: () => updateMemoryApi(
            m.id,
            { sync_locked: false },
            L('已解锁，将重新跟随本机原文件更新', 'Unlocked — will follow local file updates'),
          ),
        })
        : null,
      btn(hostMeta.key === 'shared' ? L('设为本机', 'Host-Only') : L('跨机共享', 'Share'), {
        cls: 'xs ghost',
        busyKey: `mem-upd:${m.id}`,
        title: hostMeta.key === 'shared'
          ? L('改为本机专属记忆（不再作为默认跨机共享）', 'Restrict visibility to local host only')
          : L('提升为跨机共享记忆（所有机器的 Agent 共享且可导出到规则块）', 'Promote to cross-host shared memory'),
        onclick: () => updateMemoryApi(
          m.id,
          { source_host: hostMeta.key === 'shared' ? 'local' : '' },
          hostMeta.key === 'shared' ? L('已设为本机专属', 'Set to local-only') : L('已设为跨机共享', 'Promoted to shared'),
        ),
      }),
      btn(m.pinned ? L('取消置顶', 'Unpin') : L('置顶', 'Pin'), {
        cls: 'xs ghost',
        busyKey: `mem-upd:${m.id}`,
        onclick: () => updateMemoryApi(
          m.id,
          { pinned: !m.pinned },
          m.pinned ? L('已取消置顶', 'Unpinned') : L('已置顶', 'Pinned'),
        ),
      }),
      btn(L('编辑', 'Edit'), {
        cls: 'xs',
        onclick: () => openCreateMemoryModal(m),
      }),
      btn(m.archived ? L('恢复', 'Restore') : L('归档', 'Archive'), {
        cls: 'xs ghost',
        busyKey: `mem-upd:${m.id}`,
        onclick: () => updateMemoryApi(
          m.id,
          { archived: !m.archived },
          m.archived ? L('已恢复显示', 'Restored') : L('已归档（不再参与默认检索）', 'Archived'),
        ),
      }),
      confirmDel
        ? h('span', { class: 'mem-del-confirm' },
          btn(L('确认删除', 'Confirm'), {
            cls: 'xs danger',
            busyKey: `mem-del:${m.id}`,
            onclick: () => {
              UI.memConfirmDeleteId = null;
              deleteMemoryApi(m.id, true, Boolean(m.source_path));
            },
          }),
          btn(L('取消', 'Cancel'), {
            cls: 'xs ghost',
            onclick: () => { UI.memConfirmDeleteId = null; APP.rerender(); },
          }))
        : btn(L('删除', 'Delete'), {
          cls: 'xs danger ghost',
          onclick: () => { UI.memConfirmDeleteId = m.id; APP.rerender(); },
        }))),
  h('div', { class: 'mem-card-body prose' }, renderMarkdown(displayContent || '')),
  longText
    ? h('div', { class: 'mem-expand-row' },
      btn(
        isExpanded ? L('收起正文', 'Collapse') : L('展开完整内容', 'Show full content'),
        {
          cls: 'xs ghost',
          onclick: () => {
            if (UI.memExpanded.has(m.id)) UI.memExpanded.delete(m.id);
            else UI.memExpanded.add(m.id);
            APP.rerender();
          },
        },
      ))
    : null,
  h('div', { class: 'mem-card-foot' },
    h('div', { class: 'mem-tags-row' },
      ...(m.tags || []).map((t) => h('button', {
        type: 'button',
        class: `tag mem-tag-btn${UI.memTag === t ? ' on' : ''}`,
        title: L(`按标签「${t}」筛选`, `Filter by tag #${t}`),
        onclick: () => {
          UI.memTag = UI.memTag === t ? '' : t;
          loadMemories({ silent: true });
          APP.rerender();
        },
      }, `#${t}`))),
    h('div', { class: 'mem-meta-right muted tabular' },
      m.source_path
        ? h('span', { class: 'mem-src-path trunc', title: m.source_path }, formatMemorySourcePath(m.source_path, m.source_host))
        : null,
      h('span', null, L(`更新于 ${ago(m.updated_ms)}`, `Updated ${ago(m.updated_ms)}`)),
      hit?.score && UI.memQuery.trim()
        ? span('mem-score-pill', `score ${Number(hit.score).toFixed(2)}`)
        : null)));
}

export function viewMemory() {
  if (S.memoriesState === 'idle') {
    loadMemories();
  }
  const st = S.memoriesStats || {};
  const projects = Array.isArray(st.projects) ? st.projects : [];
  const hasFilter = Boolean(
    UI.memQuery.trim()
    || UI.memScope
    || UI.memProject
    || UI.memSource
    || UI.memHost
    || UI.memTag
    || UI.memShowArchived,
  );

  const byHost = st.by_host || {};
  const knownHostIds = new Set(['local']);
  for (const hk of Object.keys(byHost)) {
    if (hk && hk !== 'shared' && (byHost[hk] > 0 || UI.memHost === hk)) {
      knownHostIds.add(hk);
    }
  }
  if (UI.memHost && UI.memHost !== 'shared') knownHostIds.add(UI.memHost);
  const orderedHostIds = ['local', ...[...knownHostIds].filter((k) => k !== 'local')];

  const hostSelect = h('select', {
    class: 'inp sm mem-filter-sel mem-host-sel',
    'aria-label': L('按机器筛选记忆', 'Filter memories by host'),
    value: UI.memHost || '',
    onchange: (e) => {
      UI.memHost = e.target.value || '';
      loadMemories({ silent: true });
      APP.rerender();
    },
  },
  h('option', { value: '' }, L('全部机器', 'All Hosts')),
  ...orderedHostIds.map((hid) => {
    const cnt = byHost[hid] || 0;
    const prefix = hid === 'local' ? '🖥 ' : '🌐 ';
    const lbl = hid === 'local'
      ? `${prefix}${L('本机', 'Local')} · ${hostDisplayName('local')} (${cnt})`
      : `${prefix}${hostDisplayName(hid)} (${cnt})`;
    return h('option', { value: hid, selected: UI.memHost === hid }, lbl);
  }),
  h('option', { value: 'shared', selected: UI.memHost === 'shared' }, L(`☁ 跨机共享 (${byHost.shared || 0})`, `☁ Shared (${byHost.shared || 0})`)));

  const scopeOptions = [
    ['', L('全部层级', 'All')],
    ['global', L(`全局 (${st.global_count || 0})`, `Global (${st.global_count || 0})`)],
    ['project', L(`项目 (${st.project_count || 0})`, `Project (${st.project_count || 0})`)],
    ['note', L(`笔记 (${st.note_count || 0})`, `Notes (${st.note_count || 0})`)],
  ];

  const sourceSelect = h('select', {
    class: 'inp sm mem-filter-sel',
    value: UI.memSource || '',
    onchange: (e) => {
      UI.memSource = e.target.value || '';
      loadMemories({ silent: true });
      APP.rerender();
    },
  },
  h('option', { value: '' }, L('全部来源', 'All sources')),
  h('option', { value: 'import_claude', selected: UI.memSource === 'import_claude' }, L(`Claude 自动记忆 (${st.by_source?.import_claude || 0})`, `Claude (${st.by_source?.import_claude || 0})`)),
  h('option', { value: 'import_codex', selected: UI.memSource === 'import_codex' }, L(`Codex 自动归纳 (${st.by_source?.import_codex || 0})`, `Codex (${st.by_source?.import_codex || 0})`)),
  h('option', { value: 'import_agy', selected: UI.memSource === 'import_agy' }, L(`AGY 规则/知识 (${st.by_source?.import_agy || 0})`, `AGY (${st.by_source?.import_agy || 0})`)),
  h('option', { value: 'mcp', selected: UI.memSource === 'mcp' }, L(`MCP 写入 (${st.by_source?.mcp || 0})`, `MCP (${st.by_source?.mcp || 0})`)),
  h('option', { value: 'manual', selected: UI.memSource === 'manual' }, L(`手动创建 (${st.by_source?.manual || 0})`, `Manual (${st.by_source?.manual || 0})`)));

  const projectSelect = h('select', {
    class: 'inp sm mem-filter-sel',
    value: UI.memProject || '',
    onchange: (e) => {
      UI.memProject = e.target.value || '';
      loadMemories({ silent: true });
      APP.rerender();
    },
  },
  h('option', { value: '' }, L('全部项目', 'All projects')),
  ...projects.map((p) => h('option', { value: p, selected: UI.memProject === p }, p)));

  let listNode;
  if (S.memoriesState === 'loading' && !S.memories.length) {
    listNode = h('div', { class: 'card' }, skeleton(6));
  } else if (S.memoriesState === 'err' && !S.memories.length) {
    listNode = errorBanner(
      L(`加载统一记忆失败：${S.memoriesErr}`, `Failed to load memories: ${S.memoriesErr}`),
      L('重试', 'Retry'),
      () => loadMemories(),
    );
  } else if (!S.memories.length) {
    listNode = emptyState(
      hasFilter
        ? L('没有匹配当前筛选条件的记忆', 'No memories match the active filters')
        : L('统一记忆库尚未写入条目', 'No shared memories yet'),
      hasFilter
        ? L('尝试更换搜索关键词或清除过滤条件。', 'Try another FTS5 keyword or reset filters.')
        : L('你可以直接「扫描导入三端历史记忆」（只读扫描，确认后再写入 starfane.db），或点击「新建记忆」，也可以直接让 Claude / Codex / AGY 通过 MCP memory_save 写入。', 'Run "Scan & Import Legacy Memories" (read-only preview) or create a memory directly; Claude, Codex & AGY can also write via MCP memory_save.'),
      h('div', { class: 'row mem-empty-acts' },
        hasFilter ? btn(L('重置筛选', 'Reset filters'), { cls: 'sm', onclick: resetFilters }) : null,
        btn(L('立即同步本机记忆', 'Sync Local Memories'), {
          cls: 'primary sm',
          busyKey: 'mem-sync',
          onclick: syncLocalMemoriesApi,
        }),
        btn(L('+ 新建记忆', '+ New Memory'), {
          cls: 'sm',
          onclick: () => openCreateMemoryModal(),
        })),
    );
  } else {
    listNode = h('div', { class: 'mem-list' }, ...S.memories.map(renderMemoryCard));
  }

  const sync = S.memorySync;
  const syncTone = sync?.last_error ? 'warn' : (sync?.enabled !== false ? 'ok' : 'muted');
  const localName = hostDisplayName('local');
  const syncText = sync?.enabled === false
    ? L(`本机（${localName}）自动同步已关闭`, `Local (${localName}) auto-sync disabled`)
    : sync?.last_sync_ms
      ? L(
        `本机（${localName}）核心记忆自动同步 · 检查于 ${ago(sync.last_sync_ms)}（监听 ${sync.watched_candidates || 0} 项）`,
        `Local (${localName}) auto-sync · checked ${ago(sync.last_sync_ms)} (${sync.watched_candidates || 0} watched)`,
      )
      : L(`本机（${localName}）核心记忆自动同步中…`, `Local (${localName}) auto-sync active…`);
  const syncTip = L(
    `仅只读监听本机（${localName}）的 ~/.claude/projects/*/memory、~/.codex/memories*/memory_summary.md、~/.gemini 规则/知识及本地工作区 .agents/rules（绝不自动抓取远端 SSH 主机磁盘文件，也绝不改写原文件）`,
    `Read-only sync of local (${localName}) Claude, Codex, and AGY memories only (never scrapes remote SSH host files or modifies disk)`,
  );

  const activeTab = UI.memTab === 'skills' ? 'skills' : 'memories';
  const skillCount = Array.isArray(S.skillsInventory?.skills) ? S.skillsInventory.skills.length : null;
  const tabBar = h('div', { class: 'mem-hub-tabs', role: 'tablist' },
    h('button', {
      type: 'button',
      role: 'tab',
      'aria-selected': String(activeTab === 'memories'),
      class: `mem-hub-tab${activeTab === 'memories' ? ' on' : ''}`,
      'data-mem-tab': 'memories',
      onclick: () => {
        UI.memTab = 'memories';
        APP.rerender();
      },
    }, L('记忆库', 'Memories'), span('tag tabular', String(st.active || 0))),
    h('button', {
      type: 'button',
      role: 'tab',
      'aria-selected': String(activeTab === 'skills'),
      class: `mem-hub-tab${activeTab === 'skills' ? ' on' : ''}`,
      'data-mem-tab': 'skills',
      onclick: () => {
        UI.memTab = 'skills';
        if (S.skillsState === 'idle') loadSkillsInventoryApi({ refresh: false, silent: true });
        APP.rerender();
      },
    }, L('Skills 资产矩阵', 'Skills Hub'), skillCount != null ? span('tag tabular', String(skillCount)) : null));

  if (activeTab === 'skills') {
    return h('div', { class: 'mem-shell' },
      h('div', { class: 'view-head mem-head' },
        h('div', null,
          h('h1', null, L('记忆与 Skills 资产中心', 'Memory & Skills Hub')),
          h('p', { class: 'muted mem-sub' }, L(
            '统一盘点本机与远程机器上的 Claude / Codex / AGY Skills，支持差异对比、按需推送与可选自动同步，覆盖前自动备份。',
            'Inspect Claude, Codex & AGY skills across all hosts with per-file diff, on-demand sync, optional auto-sync, and automatic backups.',
          ))),
        tabBar),
      viewSkillsHub());
  }

  const hasRemoteHosts = sortedHosts().some((x) => x.id !== 'local');

  return h('div', { class: 'mem-shell' },
    h('div', { class: 'view-head mem-head' },
      h('div', null,
        h('h1', null, L('记忆与 Skills 资产中心', 'Memory & Skills Hub')),
        h('p', { class: 'muted mem-sub' }, L(
          `自动只读同步本机（${localName}）记忆，支持按需拉取远端记忆与导出受控规则块，并通过 MCP 跨 Agent 检索。`,
          `Read-only auto-sync of local (${localName}) memories, plus opt-in remote pull, managed-block export, and MCP search.`,
        ))),
      h('div', { class: 'mem-head-right' },
        tabBar,
        h('div', { class: 'mem-head-actions' },
          btn(L('+ 新建记忆', '+ New Memory'), {
            cls: 'primary sm',
            onclick: () => openCreateMemoryModal(),
          }),
          btn(L('立即同步本机', 'Sync Local'), {
            cls: 'sm',
            busyKey: 'mem-sync',
            title: syncTip,
            onclick: syncLocalMemoriesApi,
          }),
          hasRemoteHosts ? btn(L('拉取远端记忆', 'Pull Remote'), {
            cls: 'sm ghost',
            'data-testid': 'pull-remote-mem-btn',
            title: L('按需只读扫描并导入指定远程机器的 Claude / Codex / AGY 记忆', 'On-demand read-only scan & import from a remote host'),
            onclick: openPullRemoteMemoryModal,
          }) : null,
          btn(L('导出规则块', 'Export Block'), {
            cls: 'sm ghost',
            'data-testid': 'export-mem-block-btn',
            title: L('将跨机共享/置顶记忆写入受控区块（<!-- starfane:memory:begin -->），保留你手写的规则', 'Write shared/pinned memories into a delimited managed block without touching manual rules'),
            onclick: openExportBlockModal,
          }),
          btn(L('高级扫描导入', 'Advanced Import'), {
            cls: 'sm ghost',
            busyKey: 'mem-scan',
            title: L('预览全部候选文件（含可选 Codex 单会话 rollout_summaries 或恢复已忽略墓碑条目）', 'Preview all files including optional Codex rollout_summaries or tombstoned entries'),
            onclick: openImportScannerModal,
          }),
          h('a', {
            class: 'btn sm ghost',
            href: '/api/memories/export',
            download: 'starfane-memories.md',
          }, L('⬇ 导出 Markdown', '⬇ Export MD')),
          btn(L('MCP 指引', 'MCP Guide'), {
            cls: 'sm ghost',
            onclick: () => { UI.modal = 'memory-guide'; APP.rerender(); },
          })))),
    h('div', { class: 'mem-stats-bar' },
      h('span', { class: `tag ${syncTone} mem-sync-pill tabular`, title: sync?.last_error || syncTip },
        h('i', { class: `dot ${sync?.last_error ? 'warn' : (sync?.enabled !== false ? 'ok' : 'muted')}` }),
        syncText),
      span('tag mem-stat-pill', L(`有效 ${st.active || 0} 条`, `${st.active || 0} active`)),
      span('tag mem-stat-pill', L(`置顶 ${st.pinned || 0}`, `${st.pinned || 0} pinned`)),
      st.sync_locked ? span('tag mem-stat-pill warn', L(`手改锁定 ${st.sync_locked}`, `${st.sync_locked} locked`)) : null,
      span('tag mem-stat-pill', L(`项目 ${projects.length} 个`, `${projects.length} projects`)),
      st.archived ? span('tag mem-stat-pill muted', L(`已归档 ${st.archived}`, `${st.archived} archived`)) : null),
    h('div', { class: 'card mem-toolbar' },
      h('div', { class: 'mem-search-row' },
        h('input', {
          type: 'search',
          class: 'inp mem-search-inp',
          'data-draft': 'mem:search',
          value: UI.memQuery,
          placeholder: L('FTS5 搜索中文/英文关键词、项目或概念（如：飞书、401、mac-xiling、sparc）…', 'FTS5 search keywords, projects, or notes…'),
          oninput: (e) => {
            UI.memQuery = e.target.value;
            triggerSearchDebounced();
          },
          onkeydown: (e) => {
            if (e.key === 'Enter') {
              if (searchDebounceTimer) {
                clearTimeout(searchDebounceTimer);
                searchDebounceTimer = 0;
              }
              loadMemories({ silent: true });
            }
          },
        }),
        UI.memQuery ? btn(L('清空', 'Clear'), {
          cls: 'sm ghost',
          onclick: () => {
            UI.memQuery = '';
            loadMemories({ silent: true });
          },
        }) : null),
      h('div', { class: 'mem-filter-row' },
        h('div', { class: 'pill-group mem-scope-group' },
          ...scopeOptions.map(([val, lbl]) => h('button', {
            type: 'button',
            class: `chip${UI.memScope === val ? ' on' : ''}`,
            onclick: () => {
              UI.memScope = val;
              loadMemories({ silent: true });
              APP.rerender();
            },
          }, lbl))),
        h('div', { class: 'mem-filter-extras' },
          hostSelect,
          projectSelect,
          sourceSelect,
          UI.memTag ? h('button', {
            type: 'button',
            class: 'chip on',
            onclick: () => { UI.memTag = ''; loadMemories({ silent: true }); },
          }, `#${UI.memTag} ×`) : null,
          h('label', { class: 'mem-arch-chk' },
            h('input', {
              type: 'checkbox',
              checked: UI.memShowArchived,
              onchange: (e) => {
                UI.memShowArchived = Boolean(e.target.checked);
                loadMemories({ silent: true });
              },
            }),
            span(null, L('含已归档', 'Archived'))),
          hasFilter ? btn(L('重置', 'Reset'), { cls: 'xs ghost', onclick: resetFilters }) : null))),
    listNode);
}

export function computeMemoryModalSig(want) {
  const busy = [
    UI.busy.has('mem-save') ? 1 : 0,
    UI.busy.has('mem-scan') ? 1 : 0,
    UI.busy.has('mem-import-apply') ? 1 : 0,
  ].join(':');
  if (want === 'memory-edit') {
    const ed = UI.memEditor || {};
    return `memory-edit|${getLang()}|${ed.mode || 'create'}|${ed.id || ''}|${ed.scope || ''}|${ed.sourceHost || 'shared'}|${ed.pinned ? 1 : 0}|${busy}`;
  }
  if (want === 'memory-import') {
    const rep = UI.memImport;
    const selSig = [...UI.memImportSelected].sort().join(',');
    const expSig = [...UI.memImportExpanded].sort().join(',');
    return `memory-import|${getLang()}|${rep ? rep.counts?.total : 'loading'}|${UI.memImportFilter}|${selSig}|${expSig}|${UI.memImportOverwrite ? 1 : 0}|${busy}`;
  }
  if (want === 'memory-pull-remote') {
    const mp = UI.memPullModal || {};
    const rep = mp.report;
    return `memory-pull-remote|${getLang()}|${mp.hostId || ''}|${mp.overwriteUpdated ? 1 : 0}|${mp.busy ? 1 : 0}|${mp.err || ''}|${rep ? `${rep.scanned}:${rep.new_count}:${rep.updated_count}:${rep.imported_count}:${rep.dry_run ? 1 : 0}` : 'none'}`;
  }
  if (want === 'memory-export-block') {
    const me = UI.memExportModal || {};
    const rep = me.report;
    return `memory-export-block|${getLang()}|${me.hostId || ''}|${me.targetFile || ''}|${me.scope || ''}|${me.busy ? 1 : 0}|${me.err || ''}|${rep ? `${rep.entries_included}:${rep.action}:${rep.dry_run ? 1 : 0}:${rep.backup_path || ''}` : 'none'}`;
  }
  return `memory-guide|${getLang()}`;
}

function buildEditMemoryModalBody() {
  const ed = UI.memEditor || (UI.memEditor = {
    mode: 'create',
    id: '',
    scope: 'project',
    project: '',
    sourceHost: 'shared',
    title: '',
    tagsStr: '',
    content: '',
    pinned: false,
  });
  const isEdit = ed.mode === 'edit' && ed.id;
  const projects = Array.isArray(S.memoriesStats?.projects) ? S.memoriesStats.projects : [];
  const hostChoices = [
    ['shared', L('☁ 跨机共享（全部主机通用）', '☁ All Hosts (Shared)')],
    ['local', `🖥 ${L('本机', 'Local')} · ${hostDisplayName('local')}`],
    ...sortedHosts()
      .filter((hr) => hr?.id && hr.id !== 'local')
      .map((hr) => [hr.id, `🌐 ${hostDisplayName(hr.id)}`]),
  ];
  if (ed.sourceHost && ed.sourceHost !== 'shared' && !hostChoices.some(([k]) => k === ed.sourceHost)) {
    hostChoices.push([ed.sourceHost, `🌐 ${hostDisplayName(ed.sourceHost)}`]);
  }
  const submit = async () => {
    const title = (ed.title || '').trim();
    const content = (ed.content || '').trim();
    if (!title || !content) return;
    const pickedHost = (ed.sourceHost || 'shared').trim();
    const payload = {
      scope: ed.scope || 'note',
      project: ed.scope === 'global' ? '' : (ed.project || '').trim(),
      title,
      content,
      tags: parseTagsCsv(ed.tagsStr),
      pinned: Boolean(ed.pinned),
      source_host: pickedHost === 'shared' ? 'shared' : pickedHost,
    };
    if (isEdit) {
      await updateMemoryApi(ed.id, payload, L('记忆已更新', 'Memory updated'));
    } else {
      await createMemoryApi({
        ...payload,
        project: payload.project || undefined,
        source_host: pickedHost === 'shared' ? undefined : pickedHost,
      });
    }
    UI.memEditor = null;
    UI.modal = null;
    APP.rerender();
  };

  return h('div', { class: 'modal-shell mem-modal-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, isEdit ? L('编辑统一记忆', 'Edit Memory') : L('新建统一记忆', 'New Memory')),
      btn('×', {
        cls: 'ghost sm modal-x-btn',
        onclick: () => { UI.modal = null; APP.rerender(); },
      })),
    h('div', { class: 'modal-body mem-form' },
      h('div', { class: 'mem-form-grid mem-form-grid-3' },
        h('label', { class: 'mem-field' },
          span('mem-lbl', L('关联机器 / 共享范围', 'Host / Scope Target')),
          h('select', {
            class: 'inp',
            value: ed.sourceHost || 'shared',
            onchange: (e) => {
              ed.sourceHost = e.target.value || 'shared';
            },
          },
          ...hostChoices.map(([val, lbl]) => h('option', { value: val, selected: (ed.sourceHost || 'shared') === val }, lbl)))),
        h('label', { class: 'mem-field' },
          span('mem-lbl', L('记忆层级', 'Scope')),
          h('select', {
            class: 'inp',
            value: ed.scope || 'project',
            onchange: (e) => {
              ed.scope = e.target.value;
              APP.rerender();
            },
          },
          h('option', { value: 'global', selected: ed.scope === 'global' }, L('全局规则 (global)', 'Global')),
          h('option', { value: 'project', selected: ed.scope === 'project' }, L('项目记忆 (project)', 'Project')),
          h('option', { value: 'note', selected: ed.scope === 'note' }, L('笔记 / 踩坑记录 (note)', 'Note')))),
        h('label', { class: 'mem-field' },
          span('mem-lbl', L('所属项目', 'Project')),
          h('input', {
            type: 'text',
            class: 'inp',
            list: 'mem-projects-dl',
            disabled: ed.scope === 'global',
            value: ed.scope === 'global' ? '' : (ed.project || ''),
            placeholder: ed.scope === 'global' ? L('全局作用域无需项目名', 'N/A for global scope') : L('例如 workflow / sparc', 'e.g. workflow'),
            oninput: (e) => { ed.project = e.target.value; },
          }),
          h('datalist', { id: 'mem-projects-dl' }, projects.map((p) => h('option', { value: p }))))),
      h('label', { class: 'mem-field' },
        span('mem-lbl', L('标题', 'Title')),
        h('input', {
          type: 'text',
          class: 'inp',
          value: ed.title || '',
          placeholder: L('简洁概括这条规则、架构事实或决策…', 'Concise memory title…'),
          oninput: (e) => { ed.title = e.target.value; },
        })),
      h('div', { class: 'mem-form-grid' },
        h('label', { class: 'mem-field' },
          span('mem-lbl', L('标签（逗号分隔）', 'Tags (comma-separated)')),
          h('input', {
            type: 'text',
            class: 'inp',
            value: ed.tagsStr || '',
            placeholder: 'feishu, build, remote',
            oninput: (e) => { ed.tagsStr = e.target.value; },
          })),
        h('label', { class: 'mem-pin-chk' },
          h('input', {
            type: 'checkbox',
            checked: Boolean(ed.pinned),
            onchange: (e) => { ed.pinned = Boolean(e.target.checked); },
          }),
          span(null, L('📌 置顶此记忆（检索优先靠前展示）', '📌 Pin memory (boost in search)')))),
      h('label', { class: 'mem-field' },
        span('mem-lbl', L('正文内容（支持 Markdown）', 'Markdown Content')),
        h('textarea', {
          class: 'inp mem-content-ta',
          rows: 9,
          value: ed.content || '',
          placeholder: L('记录关键约定、构建命令、环境坑点或跨对话事实…', 'Rules, build commands, conventions, or cross-agent context…'),
          oninput: (e) => { ed.content = e.target.value; },
        }))),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), {
        cls: 'sm',
        onclick: () => { UI.modal = null; APP.rerender(); },
      }),
      btn(isEdit ? L('保存修改', 'Save Changes') : L('写入 starfane.db', 'Save to starfane.db'), {
        cls: 'primary sm',
        busyKey: isEdit ? `mem-upd:${ed.id}` : 'mem-save',
        onclick: submit,
      })));
}

function buildImportModalBody() {
  const scanning = UI.busy.has('mem-scan');
  const rep = UI.memImport;
  const cands = Array.isArray(rep?.candidates) ? rep.candidates : [];
  const counts = rep?.counts || {};
  const filt = UI.memImportFilter || 'all';
  const filtered = cands.filter((c) => {
    if (filt === 'claude') return c.source_agent === 'claude';
    if (filt === 'codex') return c.source_agent === 'codex';
    if (filt === 'agy') return c.source_agent === 'agy';
    if (filt === 'new') return c.status === 'new' || c.status === 'updated';
    return true;
  });

  const selectCoreNew = () => {
    const s = new Set();
    for (const c of cands) {
      if ((c.status === 'new' || (UI.memImportOverwrite && c.status === 'updated')) && !c.is_rollout_summary) {
        s.add(c.candidate_id);
      }
    }
    UI.memImportSelected = s;
    APP.rerender();
  };
  const selectAllImportable = () => {
    const s = new Set();
    for (const c of cands) {
      if (c.status === 'new' || (UI.memImportOverwrite && c.status === 'updated')) {
        s.add(c.candidate_id);
      }
    }
    UI.memImportSelected = s;
    APP.rerender();
  };

  return h('div', { class: 'modal-shell mem-modal-box mem-import-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L(`导入本机（${hostDisplayName('local')}）三端历史记忆（只读预览）`, `Import Local (${hostDisplayName('local')}) Legacy Memories`)),
      btn('×', {
        cls: 'ghost sm modal-x-btn',
        onclick: () => { UI.modal = null; APP.rerender(); },
      })),
    h('div', { class: 'modal-body mem-import-body' },
      h('div', { class: 'callout ok mem-ro-notice' },
        h('strong', null, L('只读安全保证：', 'Read-only guarantee: ')),
        span(null, L(
          '本扫描仅读取 ~/.claude/projects/*/memory/、~/.codex/memories*、~/.gemini/antigravity-cli/knowledge/ 及各自规则文件做去重对比，绝不修改或删除原目录中的任何文件。',
          'Scans ~/.claude, ~/.codex, and ~/.gemini read-only and never modifies or deletes source files.',
        ))),
      scanning || !rep
        ? skeleton(5)
        : [
          h('div', { class: 'mem-import-summary' },
            span('tag mem-stat-pill', L(`共发现 ${counts.total || 0} 条`, `${counts.total || 0} found`)),
            span('tag mem-stat-pill ok', L(`新增 ${counts.new_count || 0}`, `${counts.new_count || 0} new`)),
            span('tag mem-stat-pill', L(`内容已更新 ${counts.updated_count || 0}`, `${counts.updated_count || 0} updated`)),
            span('tag mem-stat-pill muted', L(`重复跳过 ${counts.duplicate_count || 0}`, `${counts.duplicate_count || 0} duplicate`))),
          h('div', { class: 'mem-import-controls' },
            h('div', { class: 'pill-group' },
              ...[
                ['all', L(`全部 (${cands.length})`, `All (${cands.length})`)],
                ['claude', `Claude (${counts.claude_count || 0})`],
                ['codex', `Codex (${counts.codex_count || 0})`],
                ['agy', `AGY (${counts.agy_count || 0})`],
                ['new', L('仅可导入', 'Actionable')],
              ].map(([k, lbl]) => h('button', {
                type: 'button',
                class: `chip${filt === k ? ' on' : ''}`,
                onclick: () => { UI.memImportFilter = k; APP.rerender(); },
              }, lbl))),
            h('div', { class: 'row mem-import-sel-btns' },
              btn(L('仅核心记忆（排除会话日志）', 'Core only'), { cls: 'xs', onclick: selectCoreNew }),
              btn(L('全选可导入', 'Select all new'), { cls: 'xs', onclick: selectAllImportable }),
              btn(L('清空选择', 'Clear'), {
                cls: 'xs ghost',
                onclick: () => { UI.memImportSelected = new Set(); APP.rerender(); },
              }))),
          h('label', { class: 'mem-arch-chk mem-overwrite-chk' },
            h('input', {
              type: 'checkbox',
              checked: Boolean(UI.memImportOverwrite),
              onchange: (e) => { UI.memImportOverwrite = Boolean(e.target.checked); APP.rerender(); },
            }),
            span(null, L('源文件变更时覆盖更新已导入记录（针对「已更新」条目）', 'Overwrite previously imported records when source file changed'))),
          filtered.length === 0
            ? emptyState(L('当前分组下暂无候选项', 'No candidates in this filter'), L('可切换其他 Agent 来源查看。', 'Switch tabs to inspect other sources.'))
            : h('div', { class: 'mem-import-list' }, filtered.map((c) => {
              const checked = UI.memImportSelected.has(c.candidate_id);
              const disabled = (c.status === 'duplicate' && !c.tombstoned) || (c.status === 'updated' && !UI.memImportOverwrite && !c.tombstoned);
              const expanded = UI.memImportExpanded.has(c.candidate_id);
              const statusLbl = c.tombstoned
                ? L('已归档/墓碑（可恢复）', 'Tombstoned (restorable)')
                : c.status === 'new'
                  ? L('新增', 'New')
                  : c.status === 'updated'
                    ? L('已更新', 'Updated')
                    : L('已存在/重复', 'Duplicate');
              const statusCls = c.tombstoned ? 'warn' : c.status === 'new' ? 'ok' : c.status === 'updated' ? 'warn' : 'muted';
              return h('div', { class: `mem-imp-item${checked ? ' is-sel' : ''}${disabled ? ' is-dis' : ''}` },
                h('div', { class: 'mem-imp-top' },
                  h('input', {
                    type: 'checkbox',
                    checked: checked && !disabled,
                    disabled,
                    onchange: () => {
                      if (UI.memImportSelected.has(c.candidate_id)) UI.memImportSelected.delete(c.candidate_id);
                      else UI.memImportSelected.add(c.candidate_id);
                      APP.rerender();
                    },
                  }),
                  h('div', { class: 'mem-imp-meta' },
                    h('div', { class: 'mem-imp-badges' },
                      span(`mem-host-pill ${memoryHostMeta(c.source_host || 'local').cls}`, memoryHostMeta(c.source_host || 'local').label),
                      span(`tag ${statusCls}`, statusLbl),
                      agentTag(c.source_agent),
                      span(`mem-scope-pill is-${c.scope}`, scopeLabel(c.scope)),
                      c.project ? span('tag mem-proj-pill', c.project) : null,
                      c.sync_locked ? span('tag warn', L('🔒 手改锁定', '🔒 Edit-locked')) : null,
                      c.is_rollout_summary ? span('tag muted', L('Codex 会话摘要', 'Rollout Summary')) : null),
                    h('div', { class: 'mem-imp-title' }, c.title),
                    h('div', { class: 'mem-imp-path mono trunc', title: c.source_path }, c.source_path)),
                  btn(expanded ? L('收起', 'Hide') : L('预览原文', 'Preview'), {
                    cls: 'xs ghost',
                    onclick: () => {
                      if (UI.memImportExpanded.has(c.candidate_id)) UI.memImportExpanded.delete(c.candidate_id);
                      else UI.memImportExpanded.add(c.candidate_id);
                      APP.rerender();
                    },
                  })),
                expanded
                  ? h('pre', { class: 'mem-imp-pre' }, c.content)
                  : h('div', { class: 'mem-imp-preview muted' }, c.preview));
            })),
        ]),
    h('div', { class: 'modal-foot' },
      btn(L('重新扫描', 'Rescan'), {
        cls: 'sm',
        busyKey: 'mem-scan',
        onclick: () => scanMemoryImportApi().then(() => APP.rerender()),
      }),
      btn(L('取消', 'Cancel'), {
        cls: 'sm ghost',
        onclick: () => { UI.modal = null; APP.rerender(); },
      }),
      btn(
        L(`确认写入 starfane.db（已选 ${UI.memImportSelected.size} 条）`, `Import Selected (${UI.memImportSelected.size})`),
        {
          cls: 'primary sm',
          disabled: !UI.memImportSelected.size || scanning,
          busyKey: 'mem-import-apply',
          onclick: () => applyMemoryImportApi([...UI.memImportSelected], UI.memImportOverwrite),
        },
      )));
}

function buildGuideModalBody() {
  const snippet = [
    '## Shared Cross-Agent Memory (Starfane MCP)',
    '- Before modifying an unfamiliar repo or architecture rule, call `memory_search` to load shared decisions across Claude Code, Codex, and AGY.',
    '- When a durable preference, build/deploy rule, or non-obvious pitfall is established, persist it via `memory_save` (set `scope="global"` for personal rules or `scope="project"` for repo facts).',
    '- Keep outdated facts clean using `memory_update` or `memory_forget`.',
  ].join('\n');
  let copyBtnRef = null;
  const copyBtn = btn(L('复制指令片段', 'Copy snippet'), {
    cls: 'primary sm',
    onclick: () => copyText(snippet, copyBtnRef),
  });
  copyBtnRef = copyBtn;

  return h('div', { class: 'modal-shell mem-modal-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('Claude Code · Codex · AGY 统一记忆 MCP 接入说明', 'Cross-Agent MCP Memory Guide')),
      btn('×', {
        cls: 'ghost sm modal-x-btn',
        onclick: () => { UI.modal = null; APP.rerender(); },
      })),
    h('div', { class: 'modal-body stack-md' },
      h('p', { class: 'muted' }, L(
        'Starfane 已随原生 stdio MCP 向 Claude Code、Codex 与 AGY 暴露以下 4 个记忆工具，所有读写直接落地到同一份 ~/.local/state/starfane/starfane.db：',
        'Starfane exposes 4 shared memory tools on its stdio MCP server already wired into Claude Code, Codex, and AGY:',
      )),
      h('ul', { class: 'prose' },
        h('li', null, h('code', null, 'memory_search'), ' — ', L('支持中英文 FTS5 全文检索、按 scope/project/tag 过滤', 'FTS5 search + scope/project/tag filters')),
        h('li', null, h('code', null, 'memory_save'), ' — ', L('保存或按内容哈希/同标题去重更新记忆', 'Save or deduplicate/upsert memory')),
        h('li', null, h('code', null, 'memory_update'), ' — ', L('按 id 更新标题、正文、标签或置顶状态', 'Update fields, tags, or pin status')),
        h('li', null, h('code', null, 'memory_forget'), ' — ', L('默认软归档，或彻底删除失效记忆', 'Soft-archive or hard-delete obsolete entries'))),
      h('div', { class: 'mem-guide-box' },
        h('div', { class: 'mem-guide-head' },
          span('sec-h', L('推荐加入全局 CLAUDE.md / AGENTS.md 的精简提示', 'Recommended global CLAUDE.md / AGENTS.md rule')),
          copyBtn),
        h('pre', { class: 'mem-imp-pre' }, snippet))),
    h('div', { class: 'modal-foot' },
      btn(L('关闭', 'Close'), {
        cls: 'sm',
        onclick: () => { UI.modal = null; APP.rerender(); },
      })));
}

function buildPullRemoteMemoryModalBody() {
  const mp = UI.memPullModal || { hostId: '', overwriteUpdated: false, report: null, busy: false, err: '' };
  const remotes = sortedHosts().filter((x) => x.id !== 'local');
  const rep = mp.report;
  return h('div', { class: 'modal-shell mem-pull-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('按需拉取远端主机记忆', 'Pull Remote Host Memories')),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: () => APP.closeModal() })),
    h('div', { class: 'modal-body stack' },
      h('p', { class: 'muted', style: 'margin:0;font-size:12.5px' },
        L('仅在您主动触发时只读扫描所选远程机器上的 Claude / Codex / AGY 记忆文件，预览无误后再导入本机统一记忆库（自动标注所属机器，绝不修改远端原文件）。',
          'Read-only scan of Claude / Codex / AGY memories on the chosen remote host. Preview before importing; remote files are never modified.')),
      h('div', { class: 'row', style: 'gap:8px;flex-wrap:wrap;align-items:center' },
        h('select', {
          class: 'inp',
          style: 'flex:1;min-width:180px',
          disabled: mp.busy,
          onchange: (e) => {
            mp.hostId = e.target.value;
            mp.report = null;
            mp.err = '';
            APP.schedule();
            if (mp.hostId) pullRemoteMemoriesApi({ host_id: mp.hostId, dry_run: true });
          },
        }, ...remotes.map((r) => h('option', { value: r.id, selected: r.id === mp.hostId }, `${r.display_name || r.id} (${r.id})`))),
        btn(mp.busy ? L('扫描中...', 'Scanning...') : L('重新扫描预览', 'Rescan Preview'), {
          cls: 'sm',
          disabled: mp.busy || !mp.hostId,
          onclick: () => pullRemoteMemoriesApi({ host_id: mp.hostId, dry_run: true }),
        })),
      h('label', { class: 'row', style: 'font-size:12px;gap:6px;cursor:pointer' },
        h('input', {
          type: 'checkbox',
          checked: Boolean(mp.overwriteUpdated),
          onchange: (e) => { mp.overwriteUpdated = e.target.checked; APP.schedule(); },
        }),
        h('span', null, L('同时覆盖已更新的同路径远端记忆（受手改锁定保护）', 'Also update previously imported items whose remote file changed'))),
      mp.err ? h('div', { class: 'callout err', style: 'font-size:12px' }, mp.err) : null,
      mp.busy && !rep ? h('div', { class: 'card' }, skeleton(4)) : null,
      rep ? h('div', { class: 'stack-sm' },
        h('div', { class: 'row', style: 'gap:6px;flex-wrap:wrap' },
          span('tag info', L(`共扫描 ${rep.scanned} 条`, `Scanned ${rep.scanned}`)),
          span('tag ok', L(`新增 ${rep.new_count}`, `New ${rep.new_count}`)),
          span('tag warn', L(`有更新 ${rep.updated_count}`, `Updated ${rep.updated_count}`)),
          span('tag muted', L(`已存在 ${rep.duplicate_count}`, `Duplicate ${rep.duplicate_count}`)),
          !rep.dry_run ? span('tag ok', L(`已导入 ${rep.imported_count} 条`, `Imported ${rep.imported_count}`)) : null),
        rep.items?.length
          ? h('div', { class: 'mem-pull-list' }, ...rep.items.slice(0, 30).map((it) => h('div', { class: 'mem-pull-item' },
            h('div', { class: 'row', style: 'gap:6px;align-items:center' },
              span(`tag ${it.status === 'new' ? 'ok' : it.status === 'updated' ? 'warn' : 'muted'}`, it.status),
              h('strong', { style: 'font-size:12.5px' }, it.title),
              span('muted mono', it.source_path)),
            h('div', { class: 'muted', style: 'font-size:11.5px;margin-top:3px' }, it.preview))))
          : h('div', { class: 'dim', style: 'font-size:12px' }, L('该远端机器上未发现可导入的记忆文件。', 'No memory files found on this remote host.'))) : null),
    h('div', { class: 'modal-foot' },
      btn(L('关闭', 'Close'), { cls: 'ghost', disabled: mp.busy, onclick: () => APP.closeModal() }),
      btn(L('确认导入到统一记忆库', 'Import into Unified Memory'), {
        cls: 'primary',
        disabled: mp.busy || !mp.hostId || !rep || (rep.new_count === 0 && (!mp.overwriteUpdated || rep.updated_count === 0)),
        onclick: () => pullRemoteMemoriesApi({
          host_id: mp.hostId,
          dry_run: false,
          overwrite_updated: mp.overwriteUpdated,
        }),
      })));
}

function buildExportBlockModalBody() {
  const me = UI.memExportModal || { hostId: 'local', targetFile: 'agents', scope: 'shared', report: null, busy: false, err: '' };
  const allHosts = sortedHosts();
  const rep = me.report;
  const refreshPreview = () => exportMemoryManagedBlockApi({
    host_id: me.hostId,
    target_file: me.targetFile,
    scope: me.scope,
    dry_run: true,
  });

  return h('div', { class: 'modal-shell mem-export-box' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('h3', null, L('导出受控记忆规则块', 'Export Managed Memory Block')),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: () => APP.closeModal() })),
    h('div', { class: 'modal-body stack' },
      h('p', { class: 'muted', style: 'margin:0;font-size:12.5px' },
        L('仅更新目标文件中 <!-- starfane:memory:begin --> 与 <!-- starfane:memory:end --> 之间的区块，完整保留区块外所有手写规则，并在写入前自动生成 .bak 备份。',
          'Replaces only content between <!-- starfane:memory:begin --> and <!-- starfane:memory:end -->, preserving all handwritten rules outside markers and creating a .bak backup.')),
      h('div', { class: 'opt-grid' },
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('目标机器', 'Target Host')),
          h('select', {
            class: 'inp',
            disabled: me.busy,
            onchange: (e) => { me.hostId = e.target.value; me.report = null; APP.schedule(); refreshPreview(); },
          }, ...allHosts.map((hs) => h('option', { value: hs.id, selected: hs.id === me.hostId },
            hs.id === 'local' ? `${L('本机', 'Local')} · ${hs.display_name}` : `${hs.display_name || hs.id} (${hs.id})`)))),
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('目标规则文件', 'Target Rules File')),
          h('select', {
            class: 'inp',
            disabled: me.busy,
            onchange: (e) => { me.targetFile = e.target.value; me.report = null; APP.schedule(); refreshPreview(); },
          },
          h('option', { value: 'agents', selected: me.targetFile === 'agents' }, '~/.agents/AGENTS.md'),
          h('option', { value: 'claude', selected: me.targetFile === 'claude' }, '~/.claude/CLAUDE.md'),
          h('option', { value: 'codex', selected: me.targetFile === 'codex' }, '~/.codex/AGENTS.md'),
          h('option', { value: 'agy', selected: me.targetFile === 'agy' }, '~/.gemini/config/AGENTS.md')))),
      h('div', { class: 'chips' },
        h('button', {
          type: 'button',
          class: `chip${me.scope === 'shared' ? ' on' : ''}`,
          disabled: me.busy,
          onclick: () => { me.scope = 'shared'; refreshPreview(); },
        }, L('仅跨机共享 + 置顶记忆（推荐）', 'Shared + Pinned Only')),
        h('button', {
          type: 'button',
          class: `chip${me.scope === 'all' ? ' on' : ''}`,
          disabled: me.busy,
          onclick: () => { me.scope = 'all'; refreshPreview(); },
        }, L('全部全局 + 置顶记忆', 'All Global + Pinned'))),
      me.err ? h('div', { class: 'callout err', style: 'font-size:12px' }, me.err) : null,
      me.busy && !rep ? h('div', { class: 'card' }, skeleton(4)) : null,
      rep ? h('div', { class: 'stack-xs' },
        h('div', { class: 'row', style: 'gap:6px;flex-wrap:wrap' },
          span('tag info', L(`包含 ${rep.entries_included} 条记忆`, `${rep.entries_included} entries`)),
          span('tag mono', rep.target_path),
          span('tag ok', rep.action === 'replace' ? L('原地替换已有区块', 'Replace existing block') : L('末尾追加新区块', 'Append new block')),
          rep.backup_path ? span('tag ok mono', L(`已备份：${rep.backup_path}`, `Backup: ${rep.backup_path}`)) : null),
        h('pre', { class: 'mem-imp-pre', style: 'max-height:260px' }, rep.block_markdown || '')) : null),
    h('div', { class: 'modal-foot' },
      btn(L('关闭', 'Close'), { cls: 'ghost', disabled: me.busy, onclick: () => APP.closeModal() }),
      btn(L('确认安全写入规则块', 'Write Managed Block'), {
        cls: 'primary',
        disabled: me.busy || !rep,
        onclick: () => exportMemoryManagedBlockApi({
          host_id: me.hostId,
          target_file: me.targetFile,
          scope: me.scope,
          dry_run: false,
        }),
      })));
}

export function memoryModalBody(want) {
  if (want === 'memory-edit') return buildEditMemoryModalBody();
  if (want === 'memory-import') return buildImportModalBody();
  if (want === 'memory-pull-remote') return buildPullRemoteMemoryModalBody();
  if (want === 'memory-export-block') return buildExportBlockModalBody();
  return buildGuideModalBody();
}
