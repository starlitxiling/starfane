// starfane web console — Multi-Host Agent CLI Version Matrix & Safe Upgrade Modal
import { L } from './i18n.js';
import { ago, btn, errText, errorBanner, h, skeleton, span, toast } from './dom.js';
import {
  fetchAgentVersionsApi,
  getAgentUpgradeJobApi,
  loadModels,
  startAgentUpgradeApi,
} from './api.js';
import { APP, UI } from './store.js';

const MODAL_ID = 'agent-upgrade-modal';
const AGENTS = ['claude', 'codex', 'agy', 'dsh'];

const UPG_STATE = {
  open: false,
  loading: false,
  error: '',
  inventory: null,
  selectedJobId: '',
  restartIdle: false,
  forceWhileWorking: false,
  pollTimer: null,
  polling: false,
  pollFailCount: 0,
  refreshSeq: 0,
  batchRunning: false,
};

function ensureDialog() {
  let dlg = document.getElementById(MODAL_ID);
  if (dlg) return dlg;
  dlg = h('dialog', {
    id: MODAL_ID,
    class: 'modal agent-upg-modal',
    'aria-label': L('多机 Agent 版本与升级', 'Multi-Host Agent Versions & Upgrades'),
  });
  dlg.addEventListener('click', (e) => {
    if (e.target === dlg) closeAgentUpgradeModal();
  });
  dlg.addEventListener('close', () => {
    UPG_STATE.open = false;
    stopPollTimer();
  });
  document.body.appendChild(dlg);
  return dlg;
}

function stopPollTimer() {
  if (UPG_STATE.pollTimer) {
    clearTimeout(UPG_STATE.pollTimer);
    UPG_STATE.pollTimer = null;
  }
}

function scheduleJobPoll(delayMs = 650) {
  stopPollTimer();
  if (!UPG_STATE.open) return;
  const jobs = UPG_STATE.inventory?.jobs || [];
  const running = jobs.filter((j) => j.status === 'running');
  if (!running.length) {
    UPG_STATE.pollFailCount = 0;
    return;
  }
  UPG_STATE.pollTimer = setTimeout(pollRunningJobs, delayMs);
}

function mergeJobs(prevJobs, nextJobs) {
  const byId = new Map();
  for (const j of nextJobs || []) {
    if (j?.job_id) byId.set(j.job_id, j);
  }
  for (const old of prevJobs || []) {
    if (!old?.job_id) continue;
    const incoming = byId.get(old.job_id);
    if (!incoming) {
      // Preserve recently POSTed jobs not yet included in an older in-flight snapshot.
      if (old.status === 'running' || (old.started_at_ms && Date.now() - old.started_at_ms < 60_000)) {
        byId.set(old.job_id, old);
      }
    } else if (old.status !== 'running' && incoming.status === 'running') {
      // Never regress a locally observed terminal job back to running.
      byId.set(old.job_id, old);
    }
  }
  return Array.from(byId.values())
    .sort((a, b) => (b.started_at_ms || 0) - (a.started_at_ms || 0))
    .slice(0, 20);
}

async function pollRunningJobs() {
  UPG_STATE.pollTimer = null;
  if (!UPG_STATE.open || UPG_STATE.polling) return;
  const jobs = UPG_STATE.inventory?.jobs || [];
  const running = jobs.filter((j) => j.status === 'running');
  if (!running.length) return;
  UPG_STATE.polling = true;
  let anyFinished = false;
  const refreshedHosts = new Set();
  let authError = '';
  let transientErrCount = 0;
  try {
    await Promise.all(running.map(async (job) => {
      try {
        const fresh = await getAgentUpgradeJobApi(job.job_id);
        if (!fresh) return;
        const idx = jobs.findIndex((x) => x.job_id === fresh.job_id);
        if (idx >= 0) jobs[idx] = fresh;
        if (fresh.status !== 'running') {
          anyFinished = true;
          if (fresh.model_catalog_refreshed) {
            refreshedHosts.add(fresh.host_id || 'local');
          }
          if (fresh.status === 'succeeded') {
            const verDelta = fresh.from_version && fresh.to_version && fresh.from_version !== fresh.to_version
              ? `${fresh.from_version} → ${fresh.to_version}`
              : (fresh.to_version || fresh.from_version || '');
            toast(
              L(
                `${fresh.host_id} · ${fresh.agent} 升级完成${verDelta ? ` (${verDelta})` : ''}`,
                `${fresh.host_id} · ${fresh.agent} upgraded${verDelta ? ` (${verDelta})` : ''}`,
              ),
              'ok',
            );
          } else {
            toast(
              L(
                `${fresh.host_id} · ${fresh.agent} 升级失败：${fresh.error || '未知错误'}`,
                `${fresh.host_id} · ${fresh.agent} upgrade failed: ${fresh.error || 'unknown error'}`,
              ),
              'err',
            );
          }
        }
      } catch (e) {
        const status = Number(e?.status || 0);
        const code = String(e?.code || '');
        if (status === 404 || code === 'not_found') {
          const idx = jobs.findIndex((x) => x.job_id === job.job_id);
          if (idx >= 0) {
            jobs[idx] = {
              ...jobs[idx],
              status: 'failed',
              finished_at_ms: Date.now(),
              error: L('守护进程已重启或任务记录已丢失，请点击「检查更新」核对当前版本', 'Daemon restarted or upgrade job record was lost; click Check Updates to verify current version'),
            };
          }
          anyFinished = true;
        } else if (status === 401 || status === 403 || code === 'unauthorized') {
          authError = errText(e);
        } else {
          transientErrCount += 1;
        }
      }
    }));
  } finally {
    UPG_STATE.polling = false;
  }
  if (authError) {
    UPG_STATE.error = authError;
    UPG_STATE.pollFailCount = 0;
    renderAgentUpgradeModal();
    return;
  }
  if (transientErrCount > 0 && transientErrCount === running.length && !anyFinished) {
    UPG_STATE.pollFailCount += 1;
    if (UPG_STATE.pollFailCount >= 8) {
      UPG_STATE.error = L('连续多次拉取升级进度失败，已暂停轮询；请检查守护进程连接后重试', 'Repeatedly failed to poll upgrade status; paused polling. Check daemon connectivity and retry.');
      renderAgentUpgradeModal();
      return;
    }
    const backoff = Math.min(5000, 650 * (2 ** Math.min(UPG_STATE.pollFailCount, 3)));
    renderAgentUpgradeModal();
    scheduleJobPoll(backoff);
    return;
  }
  UPG_STATE.pollFailCount = 0;
  renderAgentUpgradeModal();
  if (anyFinished) {
    refreshAgentVersions(false);
    for (const hid of refreshedHosts) {
      loadModels(hid, { force: true });
    }
  } else {
    scheduleJobPoll(650);
  }
}

function closeAgentUpgradeModal() {
  UPG_STATE.open = false;
  stopPollTimer();
  const dlg = document.getElementById(MODAL_ID);
  if (dlg?.open) {
    if (typeof dlg.close === 'function') dlg.close();
    else dlg.removeAttribute('open');
  }
}

async function refreshAgentVersions(force = false) {
  const seq = ++UPG_STATE.refreshSeq;
  UPG_STATE.loading = true;
  UPG_STATE.error = '';
  renderAgentUpgradeModal();
  try {
    const inv = await fetchAgentVersionsApi({ refresh: force });
    if (seq !== UPG_STATE.refreshSeq) return;
    if (inv) {
      const mergedJobs = mergeJobs(UPG_STATE.inventory?.jobs || [], inv.jobs || []);
      UPG_STATE.inventory = { ...inv, jobs: mergedJobs };
      if (!UPG_STATE.selectedJobId && mergedJobs.length) {
        UPG_STATE.selectedJobId = mergedJobs[0].job_id;
      }
    }
    if (force) {
      toast(L('已刷新全节点 Agent 版本信息', 'Refreshed agent versions across all hosts'), 'ok');
    }
  } catch (e) {
    if (seq !== UPG_STATE.refreshSeq) return;
    UPG_STATE.error = errText(e);
  } finally {
    if (seq === UPG_STATE.refreshSeq) {
      UPG_STATE.loading = false;
      renderAgentUpgradeModal();
      scheduleJobPoll();
    }
  }
}

export function openAgentUpgradeModal() {
  if (UI.muteMenu) UI.muteMenu = false;
  if (UI.themeMenu) UI.themeMenu = false;
  if (UI.slash?.open && APP.closeSlashMenu) APP.closeSlashMenu();
  const mainModal = document.getElementById('modal');
  if (mainModal?.open && APP.closeModal) APP.closeModal();

  UPG_STATE.open = true;
  const dlg = ensureDialog();
  if (!dlg.open) {
    if (typeof dlg.showModal === 'function') dlg.showModal();
    else dlg.setAttribute('open', '');
  }
  renderAgentUpgradeModal();
  refreshAgentVersions(!UPG_STATE.inventory);
}

function runningJobFor(hostId, agent) {
  const jobs = UPG_STATE.inventory?.jobs || [];
  return jobs.find((j) => j.host_id === hostId && j.agent === agent && j.status === 'running') || null;
}

async function triggerUpgrade(hostId, agent) {
  UPG_STATE.error = '';
  try {
    const job = await startAgentUpgradeApi({
      host_id: hostId,
      agent,
      force_while_working: UPG_STATE.forceWhileWorking,
      restart_idle_sessions: UPG_STATE.restartIdle,
    });
    if (job) {
      if (!UPG_STATE.inventory) {
        UPG_STATE.inventory = { checked_at_ms: Date.now(), upstream_latest: {}, hosts: [], jobs: [] };
      }
      UPG_STATE.inventory.jobs = [
        job,
        ...(UPG_STATE.inventory.jobs || []).filter((x) => x.job_id !== job.job_id),
      ];
      UPG_STATE.selectedJobId = job.job_id;
      toast(L(`已开始升级 ${hostId} · ${agent}`, `Started upgrading ${hostId} · ${agent}`), 'info');
    }
    renderAgentUpgradeModal();
    scheduleJobPoll();
  } catch (e) {
    UPG_STATE.error = errText(e);
    if (!UPG_STATE.open) toast(UPG_STATE.error, 'err');
    renderAgentUpgradeModal();
    const bodyEl = document.querySelector(`#${MODAL_ID} .ag-upg-body`);
    if (bodyEl) bodyEl.scrollTop = 0;
  }
}

function collectOutdatedTargets() {
  const hosts = UPG_STATE.inventory?.hosts || [];
  const targets = [];
  for (const host of hosts) {
    if (!host.online) continue;
    for (const entry of host.agents || []) {
      if (!entry.can_upgrade || !entry.update_available) continue;
      if (runningJobFor(host.host_id, entry.agent)) continue;
      if ((entry.agent === 'agy' || entry.agent === 'dsh') && entry.working_sessions > 0 && !UPG_STATE.forceWhileWorking) {
        continue;
      }
      targets.push({ host_id: host.host_id, agent: entry.agent });
    }
  }
  return targets;
}

async function triggerUpgradeAllOutdated() {
  const targets = collectOutdatedTargets();
  if (!targets.length || UPG_STATE.batchRunning) return;
  UPG_STATE.batchRunning = true;
  renderAgentUpgradeModal();
  try {
    for (const t of targets) {
      await triggerUpgrade(t.host_id, t.agent);
    }
  } finally {
    UPG_STATE.batchRunning = false;
    renderAgentUpgradeModal();
  }
}

function sourceLabel(src) {
  switch (src) {
    case 'native': return 'native';
    case 'npm': return 'npm';
    case 'brew': return 'brew';
    case 'app_bundle': return 'app';
    case 'not_installed': return L('未安装', 'missing');
    default: return src || '?';
  }
}

function renderAgentCell(host, entry) {
  if (!host.online) {
    return h('td', { class: 'ag-upg-cell is-offline' }, span('muted', L('离线', 'Offline')));
  }
  if (!entry || !entry.installed) {
    return h('td', { class: 'ag-upg-cell is-missing' }, span('dim', L('未安装', 'Not installed')));
  }
  const activeJob = runningJobFor(host.host_id, entry.agent);
  const blockedByWorking = (entry.agent === 'agy' || entry.agent === 'dsh')
    && entry.working_sessions > 0
    && !UPG_STATE.forceWhileWorking;

  const statusPill = activeJob
    ? span('ag-upg-pill is-running', L('升级中…', 'Upgrading…'))
    : entry.update_available && entry.latest_version
      ? span('ag-upg-pill is-outdated mono', `→ ${entry.latest_version}`)
      : entry.latest_version
        ? span('ag-upg-pill is-ok', L('最新', 'Latest'))
        : span('ag-upg-pill is-check', L('按需检查', 'Check'));

  const alreadyLatest = Boolean(entry.latest_version) && !entry.update_available;
  const actLabel = activeJob
    ? L('查看日志', 'View Log')
    : entry.update_available
      ? L('升级', 'Upgrade')
      : alreadyLatest
        ? L('已是最新', 'Up to date')
        : L('检查升级', 'Check');

  const actBtn = h('button', {
    type: 'button',
    class: `btn xs${entry.update_available && !activeJob ? ' primary' : ''}`,
    disabled: !activeJob && (!entry.can_upgrade || blockedByWorking || alreadyLatest),
    title: blockedByWorking
      ? L(`该节点有 ${entry.working_sessions} 个运行中的 ${entry.agent} 会话，请先等待空闲或勾选下方强制升级`, `${entry.working_sessions} working ${entry.agent} session(s); wait or enable force below`)
      : alreadyLatest
        ? L('当前版本已不低于官方稳定版，已禁用以避免意外降级', 'Current version is already up to date or newer than stable; disabled to prevent downgrade')
        : (entry.note || entry.upgrade_command_preview || ''),
    onclick: () => {
      if (activeJob) {
        UPG_STATE.selectedJobId = activeJob.job_id;
        renderAgentUpgradeModal();
      } else {
        triggerUpgrade(host.host_id, entry.agent);
      }
    },
  }, actLabel);

  return h('td', {
    class: `ag-upg-cell${entry.update_available ? ' has-update' : ''}${activeJob ? ' is-busy' : ''}`,
  },
  h('div', { class: 'ag-upg-cell-top' },
    h('span', { class: 'mono ag-upg-ver', title: entry.binary_path || '' }, entry.current_version || '?'),
    span('tag ag-upg-src', sourceLabel(entry.install_source)),
    statusPill),
  entry.working_sessions > 0 || entry.duplicate_install_warning
    ? h('div', { class: 'ag-upg-cell-meta' },
      entry.working_sessions > 0
        ? span('ag-upg-warn-tag', L(`${entry.working_sessions} 运行中`, `${entry.working_sessions} active`))
        : null,
      entry.duplicate_install_warning
        ? h('span', { class: 'ag-upg-dup-tag', title: entry.duplicate_install_warning }, L('多副本冲突', 'Duplicate bin'))
        : null)
    : null,
  h('div', { class: 'ag-upg-cell-act' }, actBtn));
}

function renderJobsSection(jobs) {
  if (!jobs.length) return null;
  const selected = jobs.find((j) => j.job_id === UPG_STATE.selectedJobId) || jobs[0];
  const logPre = h('pre', { class: 'ag-upg-log mono' }, selected.log_tail || L('等待输出…', 'Waiting for output…'));

  return h('section', { class: 'ag-upg-jobs' },
    h('div', { class: 'ag-upg-jobs-head' },
      h('span', { class: 'sec-h', style: 'margin:0' }, L('升级任务与实时日志', 'Upgrade Jobs & Live Output')),
      h('div', { class: 'ag-upg-job-tabs' }, jobs.slice(0, 6).map((j) => {
        const cls = j.status === 'running' ? 'is-running' : (j.status === 'succeeded' ? 'is-ok' : 'is-err');
        const active = j.job_id === selected.job_id;
        return h('button', {
          type: 'button',
          class: `ag-upg-job-tab ${cls}${active ? ' is-selected' : ''}`,
          onclick: () => {
            UPG_STATE.selectedJobId = j.job_id;
            renderAgentUpgradeModal();
          },
        },
        h('span', { class: `tag a-${j.agent}` }, j.agent),
        span('mono', j.host_id),
        span('ag-upg-tab-st', j.status === 'running' ? '…' : (j.status === 'succeeded' ? '✓' : '✕')));
      }))),
    h('div', { class: 'ag-upg-job-detail' },
      h('div', { class: 'ag-upg-job-meta' },
        span(`ag-upg-pill ${selected.status === 'running' ? 'is-running' : (selected.status === 'succeeded' ? 'is-ok' : 'is-err')}`,
          selected.status === 'running'
            ? L('执行中…', 'Running…')
            : selected.status === 'succeeded'
              ? L('升级成功', 'Succeeded')
              : L('升级失败', 'Failed')),
        h('code', { class: 'ag-upg-cmd' }, selected.command_summary),
        selected.from_version || selected.to_version
          ? span('mono muted', `${selected.from_version || '?'} → ${selected.to_version || (selected.status === 'running' ? '…' : '?')}`)
          : null,
        selected.model_catalog_refreshed
          ? span('ag-upg-pill is-ok', L('✓ 已刷新模型列表', '✓ Models refreshed'))
          : null,
        selected.post_hooks_summary
          ? span(`ag-upg-pill ${selected.post_hooks_ok === false ? 'is-warn' : 'is-ok'}`, selected.post_hooks_summary)
          : null,
        selected.restarted_sessions > 0
          ? span('ag-upg-pill is-check', L(`已热重启 ${selected.restarted_sessions} 个空闲会话`, `Restarted ${selected.restarted_sessions} idle session(s)`))
          : null),
      selected.error ? h('div', { class: 'ag-upg-err-line' }, selected.error) : null,
      logPre));
}

function renderAgentUpgradeModal() {
  if (!UPG_STATE.open) return;
  const dlg = ensureDialog();
  const inv = UPG_STATE.inventory;
  const hosts = inv?.hosts || [];
  const jobs = inv?.jobs || [];
  const outdatedCount = collectOutdatedTargets().length;

  const head = h('div', { class: 'modal-head ag-upg-head' },
    h('div', { class: 'ag-upg-head-l' },
      h('h3', null, L('多机 Agent 版本与升级', 'Multi-Host Agent Versions & Upgrades')),
      inv?.checked_at_ms
        ? span('muted ag-upg-ts', L(`检测于 ${ago(inv.checked_at_ms)}`, `Checked ${ago(inv.checked_at_ms)}`))
        : null),
    h('div', { class: 'row ag-upg-head-r', style: 'gap:6px' },
      outdatedCount > 0
        ? btn(
          UPG_STATE.batchRunning
            ? L('提交中…', 'Starting…')
            : L(`全部升级 (${outdatedCount})`, `Upgrade All (${outdatedCount})`),
          {
            cls: 'sm primary',
            disabled: UPG_STATE.batchRunning || UPG_STATE.loading,
            onclick: triggerUpgradeAllOutdated,
          },
        )
        : null,
      btn(UPG_STATE.loading ? L('检查中…', 'Checking…') : L('检查更新', 'Check Updates'), {
        cls: 'sm ghost',
        disabled: UPG_STATE.loading,
        onclick: () => refreshAgentVersions(true),
      }),
      h('button', {
        type: 'button',
        class: 'mute-close ag-upg-close',
        title: L('关闭 (Esc)', 'Close (Esc)'),
        'aria-label': L('关闭', 'Close'),
        onclick: closeAgentUpgradeModal,
      }, '×')));

  let bodyKids;
  if (UPG_STATE.loading && !inv) {
    bodyKids = [skeleton(3), skeleton(4)];
  } else if (UPG_STATE.error && !inv) {
    bodyKids = [
      errorBanner(
        L(`版本检测失败：${UPG_STATE.error}`, `Version probe failed: ${UPG_STATE.error}`),
        L('重试', 'Retry'),
        () => refreshAgentVersions(true),
      ),
    ];
  } else {
    const upstream = inv?.upstream_latest || {};
    const table = h('div', { class: 'ag-upg-table-wrap' },
      h('table', { class: 'ag-upg-table' },
        h('thead', null,
          h('tr', null,
            h('th', { class: 'ag-upg-th-host' }, L('节点', 'Host')),
            ...AGENTS.map((ag) => h('th', null,
              h('div', { class: 'ag-upg-th-agent' },
                span(`tag a-${ag}`, ag),
                upstream[ag] ? span('mono muted ag-upg-up', `v${upstream[ag]}`) : null))))),
        h('tbody', null,
          hosts.map((host) => {
            const byAgent = new Map((host.agents || []).map((a) => [a.agent, a]));
            return h('tr', { class: host.online ? '' : 'is-offline' },
              h('td', { class: 'ag-upg-host-cell' },
                h('div', { class: 'ag-upg-host-name' },
                  h('i', { class: `dot ${host.online ? 'dot-online' : 'dot-offline'}` }),
                  h('strong', null, host.display_name || host.host_id)),
                h('div', { class: 'ag-upg-host-meta mono muted' },
                  host.host_id,
                  host.platform ? ` · ${host.platform}` : ''),
                host.error ? h('div', { class: 'ag-upg-host-err' }, host.error) : null),
              ...AGENTS.map((ag) => renderAgentCell(host, byAgent.get(ag))));
          }))));

    const optsBar = h('div', { class: 'ag-upg-opts' },
      h('label', { class: 'ag-upg-check' },
        h('input', {
          type: 'checkbox',
          checked: UPG_STATE.restartIdle,
          onchange: (e) => { UPG_STATE.restartIdle = e.target.checked; },
        }),
        span(null, L('升级后自动热重启该节点空闲的同 Agent 会话（立即生效新版本）', 'Auto hot-restart idle sessions of upgraded agent on that host'))),
      h('label', { class: 'ag-upg-check is-warn' },
        h('input', {
          type: 'checkbox',
          checked: UPG_STATE.forceWhileWorking,
          onchange: (e) => {
            UPG_STATE.forceWhileWorking = e.target.checked;
            renderAgentUpgradeModal();
          },
        }),
        span(null, L('允许在存在运行中会话时强制升级 agy / dsh（谨慎）', 'Allow forcing agy / dsh upgrade while sessions are running'))));

    bodyKids = [
      UPG_STATE.error
        ? errorBanner(UPG_STATE.error, L('关闭', 'Dismiss'), () => {
          UPG_STATE.error = '';
          renderAgentUpgradeModal();
        })
        : null,
      table,
      optsBar,
      renderJobsSection(jobs),
    ];
  }

  dlg.replaceChildren(
    h('div', { class: 'ag-upg-shell' },
      head,
      h('div', { class: 'modal-body ag-upg-body' }, ...bodyKids.filter(Boolean))));

  const logEl = dlg.querySelector('.ag-upg-log');
  if (logEl) logEl.scrollTop = logEl.scrollHeight;
}
