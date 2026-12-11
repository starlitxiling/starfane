// starfane web console — Cross-Host Skills Asset Matrix, Diff Preview & Sync Policy
import { L, getLang } from './i18n.js';
import {
  ago,
  btn,
  emptyState,
  errorBanner,
  fmtBytes,
  h,
  skeleton,
  span,
} from './dom.js';
import {
  diffSkillApi,
  loadSkillsInventoryApi,
  saveSkillsPolicyApi,
  syncSkillApi,
} from './api.js';
import { APP, S, UI, hostDisplayName } from './store.js';

const TARGET_ROOT_OPTIONS = [
  ['agents', '~/.agents/skills (通用推荐)'],
  ['claude', '~/.claude/skills (Claude Code)'],
  ['codex', '~/.codex/skills (Codex)'],
  ['agy', '~/.gemini/antigravity-cli/skills (AGY)'],
];

function hostShortLabel(hs) {
  return hs.host_id === 'local'
    ? `${L('本机', 'Local')} (${hs.display_name || 'local'})`
    : (hs.display_name || hs.host_id);
}

function skillStatusTooltip(row, hosts) {
  const activeHosts = (hosts || []).filter((hs) => hs.online && hs.supported && !hs.error);
  const insts = row?.instances || {};
  if (row.status === 'partial') {
    const missing = activeHosts.filter((hs) => !insts[hs.host_id]).map(hostShortLabel);
    const present = activeHosts.filter((hs) => Boolean(insts[hs.host_id])).map(hostShortLabel);
    if (missing.length) {
      return L(
        `缺失机器：${missing.join('、')}\n已安装：${present.join('、') || '无'}`,
        `Missing on: ${missing.join(', ')}\nInstalled on: ${present.join(', ') || 'none'}`,
      );
    }
  }
  if (row.status === 'diff') {
    const parts = activeHosts
      .filter((hs) => Boolean(insts[hs.host_id]))
      .map((hs) => `${hostShortLabel(hs)}: ${String(insts[hs.host_id].content_hash || '').slice(0, 8)}`);
    return L(`版本内容不一致：\n${parts.join('\n')}`, `Content differs:\n${parts.join('\n')}`);
  }
  if (row.status === 'synced') {
    return L('所有在线机器内容 hash 完全一致', 'Identical content hash on all online hosts');
  }
  return '';
}

function skillStatusMeta(status) {
  switch (status) {
    case 'synced':
      return { cls: 'ok', label: L('已同步', 'Synced') };
    case 'diff':
      return { cls: 'warn', label: L('版本有差异', 'Differs') };
    case 'partial':
      return { cls: 'info', label: L('部分机器缺失', 'Partial') };
    default:
      return { cls: 'muted', label: L('单机', 'Single Host') };
  }
}

function defaultSourceHostForSkill(row, hosts) {
  const insts = row?.instances || {};
  const entries = Object.entries(insts);
  if (!entries.length) return 'local';
  // Prefer host with newest mtime_ms; break ties in favor of local.
  entries.sort((a, b) => {
    const dt = (b[1]?.mtime_ms || 0) - (a[1]?.mtime_ms || 0);
    if (dt !== 0) return dt;
    if (a[0] === 'local') return -1;
    if (b[0] === 'local') return 1;
    return a[0].localeCompare(b[0]);
  });
  return entries[0][0] || (hosts[0]?.host_id || 'local');
}

function defaultTargetHostsForSkill(row, sourceHost, hosts) {
  const insts = row?.instances || {};
  const srcHash = insts[sourceHost]?.content_hash || '';
  const targets = new Set();
  for (const hItem of hosts) {
    if (!hItem.online || !hItem.supported || hItem.error) continue;
    if (hItem.host_id === sourceHost) continue;
    const dst = insts[hItem.host_id];
    if (!dst || (srcHash && dst.content_hash !== srcHash)) {
      targets.add(hItem.host_id);
    }
  }
  if (!targets.size) {
    for (const hItem of hosts) {
      if (hItem.online && hItem.supported && !hItem.error && hItem.host_id !== sourceHost) {
        targets.add(hItem.host_id);
      }
    }
  }
  return targets;
}

export function openSkillSyncModal(skillName) {
  const inv = S.skillsInventory;
  const hosts = Array.isArray(inv?.hosts) ? inv.hosts : [];
  const row = (inv?.skills || []).find((r) => r.name === skillName);
  if (!row) return;
  const sourceHost = defaultSourceHostForSkill(row, hosts);
  const targets = defaultTargetHostsForSkill(row, sourceHost, hosts);
  const previewTarget = [...targets][0] || hosts.find((x) => x.host_id !== sourceHost && x.online && x.supported)?.host_id || '';
  UI.skillModal = {
    skillName,
    sourceHost,
    targetHosts: targets,
    previewTarget,
    targetRoot: 'agents',
    diff: null,
    diffLoading: false,
    diffErr: '',
    syncResult: null,
    syncErr: '',
  };
  UI.modal = 'skill-sync';
  APP.schedule();
  if (previewTarget) {
    diffSkillApi({
      skill_name: skillName,
      source_host: sourceHost,
      target_host: previewTarget,
      target_root: 'agents',
    });
  }
}

function toggleSkillAutoRule(row, hosts) {
  const inv = S.skillsInventory;
  const curPolicy = inv?.policy || { mode: 'manual', interval_secs: 300, rules: [] };
  const rules = Array.isArray(curPolicy.rules) ? curPolicy.rules.map((r) => ({ ...r })) : [];
  const idx = rules.findIndex((r) => r.skill_name === row.name);
  if (idx >= 0) {
    rules[idx].enabled = !rules[idx].enabled;
  } else {
    const src = defaultSourceHostForSkill(row, hosts);
    const tgts = hosts
      .filter((x) => x.supported && x.host_id !== src)
      .map((x) => x.host_id);
    rules.push({
      skill_name: row.name,
      source_host: src,
      target_hosts: tgts,
      target_root: 'agents',
      enabled: true,
    });
  }
  saveSkillsPolicyApi({
    ...curPolicy,
    rules,
  });
}

function setSyncMode(nextMode) {
  const inv = S.skillsInventory;
  const curPolicy = inv?.policy || { mode: 'manual', interval_secs: 300, rules: [] };
  saveSkillsPolicyApi({
    ...curPolicy,
    mode: nextMode,
  });
}

function setSyncInterval(secs) {
  const inv = S.skillsInventory;
  const curPolicy = inv?.policy || { mode: 'manual', interval_secs: 300, rules: [] };
  saveSkillsPolicyApi({
    ...curPolicy,
    interval_secs: secs,
  });
}

function renderHostSkillCell(row, hostItem, refHash) {
  const inst = row.instances?.[hostItem.host_id];
  if (!hostItem.supported) {
    return h('div', { class: 'skill-cell is-na muted' }, L('不支持', 'N/A'));
  }
  if (!hostItem.online || hostItem.error) {
    return h('div', { class: 'skill-cell is-na muted' }, L('离线', 'Offline'));
  }
  if (!inst) {
    return h('div', { class: 'skill-cell is-missing' }, span('tag muted', L('未安装', 'Missing')));
  }
  const differs = Boolean(refHash && inst.content_hash !== refHash);
  const rootsTxt = Array.isArray(inst.roots) && inst.roots.length ? inst.roots.join(', ') : 'agents';
  return h('div', {
    class: `skill-cell ${differs ? 'is-diff' : 'is-ok'}`,
    title: `${inst.primary_path}\n${inst.file_count} files · ${fmtBytes(inst.total_bytes)}\nhash ${inst.content_hash}`,
  },
  h('span', { class: `tag ${differs ? 'warn' : 'ok'} mono` },
    differs ? L('≠ 差异', '≠ Diff') : '✓ OK'),
  h('span', { class: 'skill-cell-meta mono' }, `${rootsTxt} · ${fmtBytes(inst.total_bytes)}`));
}

export function viewSkillsHub() {
  if (S.skillsState === 'idle') {
    loadSkillsInventoryApi({ refresh: false, silent: true });
  }
  const inv = S.skillsInventory;
  const hosts = Array.isArray(inv?.hosts) ? inv.hosts : [];
  const allRows = Array.isArray(inv?.skills) ? inv.skills : [];
  const policy = inv?.policy || { mode: 'manual', interval_secs: 300, rules: [] };
  const isAutoMode = policy.mode === 'auto';
  const enabledRulesCount = (policy.rules || []).filter((r) => r.enabled).length;

  const q = String(UI.skillsQuery || '').trim().toLowerCase();
  const filter = UI.skillsFilter || 'all';
  const counts = { all: allRows.length, diff: 0, partial: 0, synced: 0 };
  for (const r of allRows) {
    if (r.status === 'diff') counts.diff += 1;
    else if (r.status === 'partial') counts.partial += 1;
    else if (r.status === 'synced') counts.synced += 1;
  }

  const shown = allRows.filter((r) => {
    if (filter !== 'all' && r.status !== filter) return false;
    if (!q) return true;
    const hay = `${r.name} ${r.description || ''}`.toLowerCase();
    return hay.includes(q);
  });

  const policyCard = h('div', { class: 'card skills-policy-card' },
    h('div', { class: 'skills-policy-top' },
      h('div', { class: 'stack-xs', style: 'gap:3px' },
        h('div', { class: 'skills-policy-title' },
          L('跨机同步模式', 'Cross-Host Sync Mode'),
          span(`tag ${isAutoMode ? 'info' : 'ok'}`,
            isAutoMode
              ? L(`自动同步已开启（${enabledRulesCount} 条规则）`, `Auto-Sync ON (${enabledRulesCount} rules)`)
              : L('手动按需同步（默认）', 'Manual On-Demand (Default)'))),
        h('div', { class: 'muted', style: 'font-size:12px' },
          isAutoMode
            ? L('仅对下方勾选「自动」的 Skill 定时同步，严格遵守“仅源端更新才覆盖 + 覆盖前自动备份”安全护栏。',
              'Periodically syncs opted-in skills only when source is newer, with automatic pre-overwrite backups.')
            : L('默认按需手动挑选推送/拉取，每次同步前预览文件 Diff 并在目标机自动备份旧版。',
              'Default manual push/pull with per-file Diff preview and automatic target backup before overwrite.'))),
      h('div', { class: 'skills-mode-switch' },
        h('button', {
          type: 'button',
          class: `chip${!isAutoMode ? ' on' : ''}`,
          disabled: UI.busy.has('skills-policy'),
          onclick: () => setSyncMode('manual'),
        }, L('手动按需（带 Diff）', 'Manual (with Diff)')),
        h('button', {
          type: 'button',
          class: `chip${isAutoMode ? ' on' : ''}`,
          disabled: UI.busy.has('skills-policy'),
          onclick: () => setSyncMode('auto'),
        }, L('开启自动同步', 'Auto-Sync')))),
    isAutoMode ? h('div', { class: 'skills-policy-auto-bar' },
      h('label', { class: 'row', style: 'gap:6px;font-size:12px' },
        span('muted', L('检查间隔：', 'Interval:')),
        h('select', {
          class: 'inp sm',
          disabled: UI.busy.has('skills-policy'),
          onchange: (e) => setSyncInterval(Number.parseInt(e.target.value, 10) || 300),
        },
        h('option', { value: '300', selected: policy.interval_secs <= 300 }, L('每 5 分钟', 'Every 5m')),
        h('option', { value: '900', selected: policy.interval_secs > 300 && policy.interval_secs <= 900 }, L('每 15 分钟', 'Every 15m')),
        h('option', { value: '1800', selected: policy.interval_secs > 900 && policy.interval_secs <= 1800 }, L('每 30 分钟', 'Every 30m')),
        h('option', { value: '3600', selected: policy.interval_secs > 1800 }, L('每 60 分钟', 'Every 60m')))),
      policy.last_auto_sync_ms
        ? span('tag mono muted', L(`上次自动检查：${ago(policy.last_auto_sync_ms)} · ${policy.last_auto_sync_summary || ''}`,
          `Last run ${ago(policy.last_auto_sync_ms)} · ${policy.last_auto_sync_summary || ''}`))
        : span('muted', L('在下方列表中勾选需要自动同步的 Skill 即可生效', 'Toggle "Auto" on any skill below to enroll it'))) : null);

  const hostsStrip = h('div', { class: 'skills-hosts-strip' },
    ...hosts.map((hs) => h('div', { class: `skills-host-pill${hs.online && hs.supported && !hs.error ? ' is-ok' : ' is-warn'}` },
      h('i', { class: `dot dot-${hs.online && !hs.error ? 'online' : 'offline'}` }),
      h('span', { class: 'skills-host-name' }, hs.host_id === 'local' ? `${L('本机', 'Local')} · ${hs.display_name}` : hs.display_name),
      span('tag mono tabular', L(`${hs.skill_count} 个`, `${hs.skill_count}`)),
      hs.error ? h('span', { class: 'skills-host-err', title: hs.error }, hs.error) : null)),
    btn(S.skillsState === 'loading' ? L('扫描中...', 'Scanning...') : L('↻ 重新扫描各机 Skills', '↻ Rescan All Hosts'), {
      cls: 'sm',
      disabled: S.skillsState === 'loading',
      onclick: () => loadSkillsInventoryApi({ refresh: true, silent: false }),
    }));

  const toolbar = h('div', { class: 'card skills-toolbar' },
    h('div', { class: 'skills-search-wrap' },
      h('input', {
        type: 'search',
        class: 'inp sm skills-search-inp',
        'data-draft': 'skills:search',
        placeholder: L('搜索 Skill 名称或用途简介...', 'Filter skill name or description...'),
        value: UI.skillsQuery || '',
        oninput: (e) => {
          UI.skillsQuery = e.target.value;
          APP.rerender();
        },
      }),
      q ? span('tag info tabular skills-match-cnt', L(`匹配 ${shown.length} / ${allRows.length}`, `${shown.length} / ${allRows.length}`)) : null,
      q ? btn(L('清空', 'Clear'), {
        cls: 'xs ghost',
        onclick: () => {
          UI.skillsQuery = '';
          APP.rerender();
        },
      }) : null),
    h('div', { class: 'chips' },
      ...[
        ['all', L(`全部 (${counts.all})`, `All (${counts.all})`)],
        ['diff', L(`有差异 (${counts.diff})`, `Differs (${counts.diff})`)],
        ['partial', L(`部分缺失 (${counts.partial})`, `Partial (${counts.partial})`)],
        ['synced', L(`已同步 (${counts.synced})`, `Synced (${counts.synced})`)],
      ].map(([val, lbl]) => h('button', {
        type: 'button',
        class: `chip${filter === val ? ' on' : ''}`,
        onclick: () => {
          UI.skillsFilter = val;
          APP.rerender();
        },
      }, lbl))));

  let bodyNode;
  if (S.skillsState === 'loading' && !inv) {
    bodyNode = h('div', { class: 'card' }, skeleton(6));
  } else if (S.skillsState === 'err' && !inv) {
    bodyNode = errorBanner(
      L(`扫描跨机 Skills 失败：${S.skillsErr}`, `Failed to scan skills: ${S.skillsErr}`),
      L('重试', 'Retry'),
      () => loadSkillsInventoryApi({ refresh: true }),
    );
  } else if (!shown.length) {
    bodyNode = emptyState(
      allRows.length ? L('没有匹配的 Skill', 'No matching skills') : L('未检测到 Skill 目录', 'No skills discovered'),
      allRows.length
        ? L('尝试清空搜索词或切换筛选状态。', 'Clear the search query or status filter.')
        : L('Starfane 会自动只读扫描 ~/.agents/skills、~/.claude/skills、~/.codex/skills 与 ~/.gemini/*/skills 下的 SKILL.md。',
          'Starfane scans ~/.agents/skills, ~/.claude/skills, ~/.codex/skills, and ~/.gemini/*/skills for SKILL.md.'),
    );
  } else {
    const canSync = hosts.filter((x) => x.online && x.supported && !x.error).length >= 2;
    bodyNode = h('div', { class: 'card skills-matrix-wrap' },
      h('div', { class: 'skills-table-scroll' },
        h('table', { class: 'skills-table' },
          h('thead', null,
            h('tr', null,
              h('th', { class: 'col-skill' }, 'Skill'),
              h('th', { class: 'col-status' }, L('状态', 'Status')),
              ...hosts.map((hs) => h('th', { class: 'col-host' },
                hs.host_id === 'local' ? L('本机', 'Local') : hs.display_name)),
              h('th', { class: 'col-acts' }, L('操作', 'Actions')))),
          h('tbody', null, ...shown.map((row) => {
            const sm = skillStatusMeta(row.status);
            const stTip = skillStatusTooltip(row, hosts);
            const refHost = defaultSourceHostForSkill(row, hosts);
            const refHash = row.instances?.[refHost]?.content_hash || '';
            return h('tr', { class: `skills-row is-${row.status}` },
              h('td', { class: 'col-skill' },
                h('div', { class: 'skill-name mono' }, row.name),
                row.description ? h('div', { class: 'skill-desc' }, row.description) : null),
              h('td', { class: 'col-status' },
                h('span', {
                  class: `tag ${sm.cls}${stTip ? ' skill-status-tip' : ''}`,
                  ...(stTip ? { title: stTip, 'data-tip': stTip, tabindex: '0' } : {}),
                }, sm.label)),
              ...hosts.map((hs) => h('td', { class: 'col-host' }, renderHostSkillCell(row, hs, refHash))),
              h('td', { class: 'col-acts' },
                h('div', { class: 'skills-row-acts' },
                  btn(L('对比 / 同步', 'Diff / Sync'), {
                    cls: 'xs',
                    disabled: !canSync,
                    title: canSync
                      ? L('预览文件级 Diff 并选择目标机器同步（覆盖前自动备份）', 'Preview file diff and sync with pre-overwrite backup')
                      : L('至少需要 2 台在线且支持 SSH/Bridge 的机器才能跨机同步', 'Need at least 2 online SSH/Bridge hosts to sync'),
                    onclick: () => openSkillSyncModal(row.name),
                  }),
                  h('label', {
                    class: 'skills-auto-chk',
                    title: L('将此 Skill 加入自动同步规则（需上方开启自动同步模式）', 'Enroll this skill in auto-sync rules'),
                  },
                  h('input', {
                    type: 'checkbox',
                    checked: Boolean(row.auto_sync_enabled),
                    disabled: UI.busy.has('skills-policy'),
                    onchange: () => toggleSkillAutoRule(row, hosts),
                  }),
                  h('span', null, L('自动', 'Auto'))))));
          })))));
  }

  return h('div', { class: 'skills-hub stack' },
    policyCard,
    hostsStrip,
    toolbar,
    bodyNode);
}

// ---------------------------------------------------------------------------
// Diff & Sync Modal (`UI.modal === 'skill-sync'`)
// ---------------------------------------------------------------------------

export function computeSkillModalSig() {
  const sm = UI.skillModal || {};
  const df = sm.diff;
  const dfSig = df
    ? `${df.identical ? 1 : 0}:${df.added_count}:${df.modified_count}:${df.deleted_count}:${df.target_is_newer ? 1 : 0}:${df.source_host}->${df.target_host}`
    : '';
  const tgtsSig = [...(sm.targetHosts || [])].sort().join(',');
  const resSig = sm.syncResult ? (sm.syncResult.results || []).map((r) => `${r.host_id}:${r.ok ? 1 : 0}`).join(',') : '';
  return [
    'skill-sync',
    getLang(),
    sm.skillName || '',
    sm.sourceHost || '',
    sm.previewTarget || '',
    sm.targetRoot || 'agents',
    tgtsSig,
    sm.diffLoading ? 1 : 0,
    sm.diffErr || '',
    dfSig,
    sm.syncErr || '',
    resSig,
    UI.busy.has('skill-sync') ? 1 : 0,
  ].join('|');
}

function renderColorizedDiff(diffText) {
  const lines = String(diffText || '').split('\n');
  return h('pre', { class: 'skill-diff-pre mono' }, ...lines.map((line, i) => {
    const cls = line.startsWith('+ ') ? 'skill-diff-ln is-add'
      : line.startsWith('- ') ? 'skill-diff-ln is-del'
        : line.startsWith('@@') ? 'skill-diff-ln is-hunk'
          : 'skill-diff-ln';
    return h('span', { class: cls }, i + 1 < lines.length ? `${line}\n` : line);
  }));
}

export function skillModalBody() {
  const sm = UI.skillModal || {};
  const inv = S.skillsInventory;
  const hosts = Array.isArray(inv?.hosts) ? inv.hosts : [];
  const row = (inv?.skills || []).find((r) => r.name === sm.skillName);
  const availSourceHosts = hosts.filter((x) => row?.instances?.[x.host_id] && x.online && x.supported && !x.error);
  const availTargetHosts = hosts.filter((x) => x.host_id !== sm.sourceHost && x.online && x.supported && !x.error);
  const syncBusy = UI.busy.has('skill-sync');

  const triggerDiff = (src, dst, root) => {
    if (!src || !dst) return;
    diffSkillApi({
      skill_name: sm.skillName,
      source_host: src,
      target_host: dst,
      target_root: root,
    });
  };

  let diffSection;
  if (!sm.previewTarget) {
    diffSection = h('div', { class: 'callout', style: 'font-size:12px' }, L('请选择一台目标机器以预览 Diff。', 'Select a target host to preview Diff.'));
  } else if (sm.diffLoading) {
    diffSection = h('div', { class: 'card' }, skeleton(4));
  } else if (sm.diffErr) {
    diffSection = h('div', { class: 'callout err', style: 'font-size:12px' }, sm.diffErr);
  } else if (sm.diff) {
    const df = sm.diff;
    const changedFiles = (df.files || []).filter((f) => f.status !== 'unchanged');
    diffSection = h('div', { class: 'skill-diff-box stack-sm' },
      h('div', { class: 'skill-diff-head' },
        h('span', { class: `tag ${df.identical ? 'ok' : 'info'}` },
          df.identical
            ? L('内容完全一致，无需覆盖', 'Identical — no changes needed')
            : L(`+${df.added_count} 新增 · ~${df.modified_count} 修改 · -${df.deleted_count} 删除`,
              `+${df.added_count} added · ~${df.modified_count} modified · -${df.deleted_count} deleted`)),
        span('tag mono muted', `${hostDisplayName(df.source_host)} → ${hostDisplayName(df.target_host)}`),
        !df.target_exists ? span('tag ok', L('目标机首次安装', 'Fresh install on target')) : null),
      df.target_is_newer
        ? h('div', { class: 'callout warn', style: 'font-size:12px' },
          L('⚠ 注意：目标机器上的该 Skill 修改时间比源机器更新！继续同步前系统会自动在目标机备份旧版本到 ~/.local/state/starfane/skill-backups/。',
            '⚠ Warning: Target skill has a newer mtime than source. Existing target files will be backed up automatically before overwrite.'))
        : null,
      changedFiles.length
        ? h('div', { class: 'skill-diff-files stack-xs' }, ...changedFiles.map((f) => h('div', { class: 'skill-diff-file' },
          h('div', { class: 'skill-diff-file-head' },
            span(`tag ${f.status === 'added' ? 'ok' : f.status === 'deleted' ? 'err' : 'warn'} mono`, f.status),
            h('span', { class: 'mono', style: 'font-size:12px;font-weight:600' }, f.path),
            f.source_bytes != null ? span('muted mono', fmtBytes(f.source_bytes)) : null),
          f.diff_preview ? renderColorizedDiff(f.diff_preview) : null)))
        : null);
  }

  let resultSection = null;
  if (sm.syncResult?.results?.length) {
    resultSection = h('div', { class: 'stack-xs' }, ...sm.syncResult.results.map((r) => h('div', {
      class: `callout ${r.ok ? 'ok' : 'err'}`,
      style: 'font-size:12px',
    }, r.ok
      ? L(`✓ ${hostDisplayName(r.host_id)}：已写入 ${r.files_written} 个文件（${fmtBytes(r.total_bytes)}）${r.backup_path ? `，旧版已备份至 ${r.backup_path}` : ''}`,
        `✓ ${hostDisplayName(r.host_id)}: wrote ${r.files_written} files (${fmtBytes(r.total_bytes)})${r.backup_path ? `, backup: ${r.backup_path}` : ''}`)
      : `✕ ${hostDisplayName(r.host_id)}：${r.error || 'failed'}`)));
  }

  return h('div', { class: 'modal-shell skill-sync-modal' },
    h('div', { class: 'sheet-handle', 'aria-hidden': 'true' }),
    h('div', { class: 'modal-head' },
      h('div', { class: 'row', style: 'gap:8px;min-width:0' },
        h('h3', { class: 'trunc' }, L('跨机同步 Skill', 'Sync Skill Across Hosts')),
        span('tag mono info', sm.skillName || '')),
      btn(L('关闭', 'Close'), { cls: 'ghost sm', onclick: () => APP.closeModal() })),
    h('div', { class: 'modal-body stack' },
      h('div', { class: 'opt-grid' },
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('源机器（推送基准）', 'Source Host')),
          h('select', {
            class: 'inp',
            disabled: syncBusy,
            onchange: (e) => {
              sm.sourceHost = e.target.value;
              sm.targetHosts = defaultTargetHostsForSkill(row, sm.sourceHost, hosts);
              sm.previewTarget = [...sm.targetHosts][0] || '';
              sm.syncResult = null;
              APP.schedule();
              triggerDiff(sm.sourceHost, sm.previewTarget, sm.targetRoot);
            },
          }, ...availSourceHosts.map((hs) => h('option', {
            value: hs.host_id,
            selected: hs.host_id === sm.sourceHost,
          }, hs.host_id === 'local' ? `${L('本机', 'Local')} · ${hs.display_name}` : hs.display_name)))),
        h('div', { class: 'stack-xs' },
          h('label', { class: 'lbl', style: 'margin:0' }, L('目标安装目录', 'Target Skills Directory')),
          h('select', {
            class: 'inp',
            disabled: syncBusy,
            onchange: (e) => {
              sm.targetRoot = e.target.value;
              APP.schedule();
              triggerDiff(sm.sourceHost, sm.previewTarget, sm.targetRoot);
            },
          }, ...TARGET_ROOT_OPTIONS.map(([val, lbl]) => h('option', {
            value: val,
            selected: val === sm.targetRoot,
          }, lbl))))),
      h('div', { class: 'stack-xs' },
        h('label', { class: 'lbl', style: 'margin:0' }, L('目标机器（勾选要同步的主机，点击预览对应 Diff）', 'Target Hosts (check to sync, click to inspect diff)')),
        h('div', { class: 'skills-target-list' }, ...availTargetHosts.map((hs) => {
          const checked = sm.targetHosts.has(hs.host_id);
          const isPrev = sm.previewTarget === hs.host_id;
          return h('div', { class: `skills-target-chip${checked ? ' is-checked' : ''}${isPrev ? ' is-preview' : ''}` },
            h('input', {
              type: 'checkbox',
              checked,
              disabled: syncBusy,
              onchange: (e) => {
                if (e.target.checked) sm.targetHosts.add(hs.host_id);
                else sm.targetHosts.delete(hs.host_id);
                APP.schedule();
              },
            }),
            h('button', {
              type: 'button',
              class: 'skills-target-name',
              onclick: () => {
                sm.previewTarget = hs.host_id;
                APP.schedule();
                triggerDiff(sm.sourceHost, hs.host_id, sm.targetRoot);
              },
            }, hs.host_id === 'local' ? `${L('本机', 'Local')} · ${hs.display_name}` : hs.display_name));
        }))),
      diffSection,
      resultSection,
      sm.syncErr ? h('div', { class: 'callout err', style: 'font-size:12px' }, sm.syncErr) : null),
    h('div', { class: 'modal-foot' },
      btn(L('取消', 'Cancel'), { cls: 'ghost', disabled: syncBusy, onclick: () => APP.closeModal() }),
      btn(L(`确认同步到 ${sm.targetHosts?.size || 0} 台机器（自动备份旧版）`, `Sync to ${sm.targetHosts?.size || 0} Host(s) (Auto-Backup)`), {
        cls: 'primary',
        disabled: syncBusy || !(sm.targetHosts?.size > 0),
        busyKey: 'skill-sync',
        onclick: () => syncSkillApi({
          skill_name: sm.skillName,
          source_host: sm.sourceHost,
          target_hosts: [...sm.targetHosts],
          target_root: sm.targetRoot,
          dry_run: false,
        }),
      })));
}
