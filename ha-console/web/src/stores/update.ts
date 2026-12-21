import { reactive } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api } from '@/api/bridge';
import { state } from '@/stores/app';
import type { ClusterStatus, HaNode, UpdateAsset, UpdateCheck, UpdatePlatformAssets, UpdateStatus } from '@/types';

declare const __APP_VERSION__: string;

export function verCmp(a: string, b: string): number {
  const pa = a.split('.').map((x) => parseInt(x, 10) || 0);
  const pb = b.split('.').map((x) => parseInt(x, 10) || 0);
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const d = (pa[i] ?? 0) - (pb[i] ?? 0);
    if (d !== 0) return d > 0 ? 1 : -1;
  }
  return 0;
}

function normalizeAsset(a: UpdateAsset | null | undefined): UpdateAsset | null {
  if (!a) return null;
  return { ...a, name: a.name || a.file || '', size: Number(a.size) || 0, signature: a.signature || '' };
}

export function normalizeCheck(raw: UpdateCheck): UpdateCheck {
  const agents: Record<string, UpdatePlatformAssets> = {};
  for (const [platform, p] of Object.entries(raw.agents || {})) {
    agents[platform] = {
      agent: normalizeAsset(p?.agent),
      updater: normalizeAsset(p?.updater),
    };
  }
  let agent = normalizeAsset(raw.agent);
  let updater = normalizeAsset(raw.updater);
  if (!agent) agent = agents.windows?.agent ?? null;
  if (!updater) updater = agents.windows?.updater ?? null;
  if (!agents.windows && (agent || updater)) agents.windows = { agent, updater };
  return {
    ...raw,
    agent,
    updater,
    console: normalizeAsset(raw.console),
    agents,
  };
}

/** 节点列表按 IP 去重：保留版本最高或在线的那条（与旧 AboutView 行为一致） */
export function dedupeNodes(): HaNode[] {
  const list = state.cluster?.nodes ?? [];
  const byIp = new Map<string, HaNode>();
  for (const n of list) {
    const prev = byIp.get(n.ip);
    if (!prev || verCmp(n.agentVersion || '0.0.0', prev.agentVersion || '0.0.0') > 0 || (!prev.online && n.online)) byIp.set(n.ip, n);
  }
  return [...byIp.values()];
}

export interface UpdateRun {
  latest: string;
  startedAt: number;
  finishedAt?: number;
  state: 'running' | 'done' | 'partial' | 'failed' | 'interrupted';
  targets: string[];
  okCount: number;
  failed: { target: string; error: string }[];
  log: string[];
}

const STORAGE_PREFIX = 'mssqlha.update.v1:';
const MAX_LOG_LINES = 500;
const CHECK_STALE_MS = 10 * 60 * 1000;

function clusterKey(): string {
  return state.cluster?.clusterId || state.selectedIp || state.selectedName || 'default';
}
function storageKey(key = clusterKey()): string {
  return `${STORAGE_PREFIX}${key}`;
}

export const updateStore = reactive({
  check: null as UpdateCheck | null,
  checkedAt: 0,
  checking: false,
  consoleBusy: false,
  agentBusy: false,
  relayLog: [] as string[],
  run: null as UpdateRun | null,
});

let activeKey = '';
let persistTimer: ReturnType<typeof setTimeout> | null = null;

function persistNow() {
  if (persistTimer) {
    clearTimeout(persistTimer);
    persistTimer = null;
  }
  try {
    const key = activeKey || clusterKey();
    const payload = {
      schema: 1,
      check: updateStore.check,
      checkedAt: updateStore.checkedAt,
      relayLog: updateStore.relayLog.slice(-MAX_LOG_LINES),
      run: updateStore.run,
    };
    localStorage.setItem(storageKey(key), JSON.stringify(payload));
  } catch {
    /* localStorage 不可用时仅保留内存状态 */
  }
}

function persistSoon() {
  if (persistTimer) return;
  persistTimer = setTimeout(() => {
    persistTimer = null;
    persistNow();
  }, 300);
}

/** 根据当前集群加载/切换持久化的更新检查结果和日志，切页回来不会清空 */
export function syncUpdateStore() {
  const key = clusterKey();
  if (key === activeKey) return;
  activeKey = key;
  updateStore.check = null;
  updateStore.checkedAt = 0;
  updateStore.checking = false;
  updateStore.consoleBusy = false;
  updateStore.agentBusy = false;
  updateStore.relayLog = [];
  updateStore.run = null;
  try {
    const raw = localStorage.getItem(storageKey(key));
    if (!raw) return;
    const data = JSON.parse(raw) as {
      schema?: number;
      check?: UpdateCheck | null;
      checkedAt?: number;
      relayLog?: string[];
      run?: UpdateRun | null;
    };
    if (data?.check) updateStore.check = normalizeCheck(data.check);
    updateStore.checkedAt = Number(data?.checkedAt) || 0;
    updateStore.relayLog = Array.isArray(data?.relayLog) ? data.relayLog.slice(-MAX_LOG_LINES) : [];
    if (data?.run) updateStore.run = { ...data.run, log: Array.isArray(data.run.log) ? data.run.log.slice(-MAX_LOG_LINES) : [] };
    // 控制台重启后原来的更新流程已不在内存中：标记为中断并解锁按钮，用户可再次点击续传
    if (updateStore.run?.state === 'running') {
      updateStore.run.state = 'interrupted';
      updateStore.run.finishedAt = Date.now();
      const line = '控制台进程已重启，上次更新流程已中断；可再次点击更新继续剩余节点';
      if (!updateStore.relayLog.includes(line)) updateStore.relayLog = [...updateStore.relayLog, line].slice(-MAX_LOG_LINES);
      persistNow();
    }
  } catch {
    /* 缓存损坏时按空状态处理 */
  }
}

export function isCheckStale(): boolean {
  return !!updateStore.check && Date.now() - updateStore.checkedAt > CHECK_STALE_MS;
}

export async function refreshClusterStatus() {
  let st: ClusterStatus | null = null;
  try {
    st = await api.status();
  } catch {
    /* 当前选中节点可能在重启或离线：先用已有节点列表逐节点探测版本 */
  }
  const baseNodes = st?.nodes ?? state.cluster?.nodes ?? [];
  // cluster.status 里的 agentVersion 来自各节点本地缓存的成员表，另一节点刚重启升级后
  // 可能还保留旧版本；这里直接向每台在线 agent 询问自身 app.info 校正版本和在线状态。
  const targets = [...new Set(baseNodes.filter((n) => n?.ip).map((n) => `${n.ip}:${n.agentPort || 18630}`))];
  const versions = new Map<string, string>();
  await Promise.all(targets.map(async (target) => {
    try {
      const info = await api.infoAt(target, 3000);
      const ver = String(info?.version || '').trim();
      if (ver) versions.set(target, ver);
    } catch { /* 节点离线或正在重启，保留原值 */ }
  }));
  for (const n of baseNodes) {
    const ver = versions.get(`${n.ip}:${n.agentPort || 18630}`);
    if (!ver) continue;
    n.agentVersion = ver;
    n.online = true;
  }
  if (st) state.cluster = st;
  else if (state.cluster) state.cluster = { ...state.cluster, nodes: baseNodes };
}

function log(s: string) {
  const t = new Date();
  const hh = String(t.getHours()).padStart(2, '0');
  const mm = String(t.getMinutes()).padStart(2, '0');
  const ss = String(t.getSeconds()).padStart(2, '0');
  const line = `${hh}:${mm}:${ss} ${s}`;
  updateStore.relayLog = [...updateStore.relayLog, line].slice(-MAX_LOG_LINES);
  if (updateStore.run) updateStore.run.log = updateStore.relayLog.slice(-MAX_LOG_LINES);
  persistSoon();
}

export async function doCheck(proxy: string, proxyType: string, auto = false) {
  if (updateStore.checking) return;
  updateStore.checking = true;
  try {
    syncUpdateStore();
    const data = await api.updateCheck(proxy.trim(), proxyType);
    updateStore.check = normalizeCheck(data);
    updateStore.checkedAt = Date.now();
    persistNow();
    if (!auto) {
      const c = updateStore.check;
      const consoleNeeds = !!c?.console && verCmp(c.latest, __APP_VERSION__) > 0;
      const agentNeeds = !!c && Object.values(c.agents || {}).some((p) => !!p?.agent && !!p?.updater)
        && dedupeNodes().some((n) => n.online && verCmp(c.latest, n.agentVersion || '0.0.0') > 0);
      if (!consoleNeeds && !agentNeeds) MessagePlugin.success('已是最新版本');
    }
  } catch (e) {
    if (!auto) MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    updateStore.checking = false;
  }
}

export async function updateConsoleNow(a: UpdateAsset, proxy: string, proxyType: string) {
  updateStore.consoleBusy = true;
  try {
    // 下载验包和自动卸载/安装/重启都交给本机 helper，成功后本进程退出
    await api.updateConsole(a.url, a.sha256, a.name, proxy.trim(), proxyType, a.signature || '');
    MessagePlugin.success('更新包已校验，正在自动卸载、安装并启动新版本');
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    updateStore.consoleBusy = false;
  }
}

function nodePlatform(n: HaNode): 'windows' | 'linux' | null {
  const os = (n.os || '').toLowerCase();
  if (os.includes('podman') || os.includes('docker')) return null;
  if (os.includes('win')) return 'windows';
  if (os.includes('linux')) return 'linux';
  return null;
}

const safeName = (n: string) => n.replace(/[^A-Za-z0-9-_]/g, '-') || 'update.bin';

/** 分片 id 带上包 SHA 前 12 位，避免把上一个版本的残留分片当成当前包的续传依据 */
function pushId(name: string, sha256: string): string {
  const base = safeName(name).slice(0, 48);
  const tag = (sha256 || '').replace(/[^A-Za-z0-9]/g, '').slice(0, 12);
  return tag ? `${base}-${tag}` : base;
}

async function readAll(file: string): Promise<string[]> {
  const chunks: string[] = [];
  let offset = 0;
  for (;;) {
    const r = await api.updateReadLocal(file, offset, 1 << 20);
    if (r.base64) chunks.push(r.base64);
    offset += 1 << 20;
    if (r.eof) break;
  }
  return chunks;
}

function baseFileName(file: string): string {
  return String(file || '').replace(/\\/g, '/').split('/').pop() || '';
}

/** 让旧版 agent 也能安全续传/重试：它在收到分片后才会把 received 推进到 index+1 */
async function waitChunkAccepted(target: string, fileName: string, index: number, total: number): Promise<boolean> {
  for (let k = 0; k < 6; k++) {
    await new Promise((resolve) => setTimeout(resolve, 700));
    try {
      const st: UpdateStatus = await api.updateStatus(target, 5000);
      const rec = Number(st?.received) || 0;
      if (baseFileName(st?.file) === fileName && rec >= index + 1 && rec <= total) return true;
    } catch {
      /* 节点忙或重启中，继续等状态 */
    }
  }
  return false;
}

/**
 * 分发一个更新包的所有分片：
 * - 先按节点当前 updateStatus 决定续传起点（重试更新时不必从第 1 片重来）
 * - 单片超时先查状态确认是否已在节点落盘，避免对旧版 agent 重复追加
 * - 失败自动退避重试，最终仍失败才抛出带片号的错误
 */
async function pushPackageChunks(
  target: string,
  ip: string,
  kind: 'agent' | 'updater',
  id: string,
  chunks: string[],
): Promise<void> {
  const total = chunks.length;
  const fileName = `push-${id}.bin`;
  let start = 0;
  try {
    const st: UpdateStatus = await api.updateStatus(target, 5000);
    const rec = Number(st?.received) || 0;
    if (baseFileName(st?.file) === fileName && st?.phase === 'downloading' && rec > 0 && rec <= total) {
      start = rec;
    }
  } catch {
    /* 读取状态失败则从头分发 */
  }

  const maxAttempts = 4;
  for (let i = start; i < total; i++) {
    let accepted = false;
    let lastErr: unknown = null;
    for (let attempt = 1; attempt <= maxAttempts && !accepted; attempt++) {
      try {
        log(`${kind} ${ip} 包分发 ${i + 1}/${total} 片${attempt > 1 ? `（第 ${attempt} 次尝试）` : ''}`);
        await api.updatePush(id, i, total, chunks[i], target);
        accepted = true;
      } catch (e) {
        lastErr = e;
        accepted = await waitChunkAccepted(target, fileName, i, total);
        if (!accepted) {
          log(`${kind} ${ip} 包第 ${i + 1}/${total} 片未确认落盘：${e instanceof Error ? e.message : String(e)}`);
          if (attempt < maxAttempts) {
            await new Promise((resolve) => setTimeout(resolve, attempt * 1200));
          }
        }
      }
    }
    if (!accepted) {
      throw new Error(`${kind} 包第 ${i + 1}/${total} 片分发失败：${lastErr instanceof Error ? lastErr.message : String(lastErr)}`);
    }
  }
}

/** 单个节点验证成功后立即回填集群视图，下方 Agent 节点表无需等全部节点完成再刷新版本 */
function markNodeVersion(ip: string, agentPort: number, version: string) {
  const nodes = state.cluster?.nodes;
  if (!nodes?.length) return;
  const port = agentPort || 18630;
  for (const n of nodes) {
    if (n.ip === ip && (n.agentPort || 18630) === port) {
      n.agentVersion = version;
      n.online = true;
    }
  }
}

interface PreparedPlatform {
  agent: UpdateAsset;
  updater: UpdateAsset;
  agentChunks: string[];
  updaterChunks: string[];
}

/** 按节点平台下载多平台 agent/updater 包，再逐节点分发执行更新 */
export async function updateAgents(proxy = '', proxyType = 'prefix') {
  syncUpdateStore();
  if (updateStore.agentBusy || updateStore.consoleBusy || !updateStore.check) return;
  const latest = updateStore.check.latest;
  const check = updateStore.check;
  const agentsMap = check.agents || {};
  const prevTarget = state.selectedIp;
  // 点击后立即禁用按钮，直到所有目标节点的分发、重启验证与最终状态刷新全部结束
  updateStore.agentBusy = true;
  updateStore.relayLog = [];
  const run: UpdateRun = {
    latest,
    startedAt: Date.now(),
    state: 'running',
    targets: [],
    okCount: 0,
    failed: [],
    log: [],
  };
  updateStore.run = run;
  persistNow();
  try {
    await refreshClusterStatus();
    const outdated = dedupeNodes().filter((n) => verCmp(latest, n.agentVersion || '0.0.0') > 0);
    const onlineCandidates = outdated.filter((n) => n.online);
    const offline = outdated.filter((n) => !n.online);
    for (const n of offline) log(`节点 ${n.ip} 当前离线，跳过在线更新`);
    // 下载前先逐节点直接查自身 app.info：成员表缓存可能落后，若节点实际已是目标版本则跳过，
    // 避免对相同版本节点重复下载/分发执行。
    const targets: HaNode[] = [];
    for (const n of onlineCandidates) {
      const target = `${n.ip}:${n.agentPort || 18630}`;
      try {
        const info = await api.infoAt(target, 3000);
        const ver = String(info?.version || '').trim();
        if (ver) {
          n.agentVersion = ver;
          markNodeVersion(n.ip, n.agentPort || 18630, ver);
          if (verCmp(latest, ver) <= 0) {
            log(`节点 ${target} 已是 v${ver}，跳过更新`);
            continue;
          }
        }
      } catch { /* 探活失败保留为候选，后续分发阶段处理错误 */ }
      targets.push(n);
    }
    if (!targets.length) {
      if (offline.length) MessagePlugin.warning('其余旧版本 agent 当前离线，无法在线更新');
      else MessagePlugin.success('所有在线 agent 节点已是最新版本');
      run.state = 'done';
      run.finishedAt = Date.now();
      persistNow();
      return;
    }
    const byPlatform = new Map<string, HaNode[]>();
    for (const n of targets) {
      const rawOs = (n.os || '').toLowerCase();
      if (rawOs.includes('podman') || rawOs.includes('docker')) {
        log(`节点 ${n.ip} 为容器 Agent，请通过重建镜像升级，已跳过`);
        continue;
      }
      const platform = nodePlatform(n);
      if (!platform) {
        log(`节点 ${n.ip} 平台未知（${n.os || '未知'}），已跳过`);
        continue;
      }
      const list = byPlatform.get(platform) || [];
      list.push(n);
      byPlatform.set(platform, list);
    }
    if (!byPlatform.size) {
      MessagePlugin.warning('没有可自动更新的原生平台节点');
      run.state = 'failed';
      run.finishedAt = Date.now();
      persistNow();
      return;
    }
    const targetCount = [...byPlatform.values()].reduce((sum, list) => sum + list.length, 0);
    const targetNodes = [...byPlatform.values()].flat();
    run.targets = targetNodes.map((n) => `${n.ip}:${n.agentPort || 18630}`);
    // 下载前完成更新范围分析：明确节点清单、平台与需要下载的文件
    const needNodes = targetNodes
      .map((n) => `${n.ip}:${n.agentPort || 18630}[${nodePlatform(n) || '未知'}]`)
      .join('、');
    const needFiles = [...byPlatform.keys()].map((p) => `${p}(agent/updater)`).join('、');
    log(`开始更新 agent，目标版本 ${latest}，共 ${targetCount} 个节点，涉及 ${byPlatform.size} 个平台`);
    log(`更新前分析：目标版本 ${latest}，需更新 ${targetCount} 个节点：${needNodes}；需下载：${needFiles}`);
    persistNow();
    const prepared = new Map<string, PreparedPlatform>();
    for (const [platform, list] of byPlatform) {
      const assets = agentsMap[platform];
      if (!assets?.agent || !assets?.updater) {
        log(`缺少 ${platform} 平台的 agent/updater 更新包，跳过 ${list.length} 个节点`);
        continue;
      }
      const fa = await api.updateFetch(assets.agent.url, safeName(assets.agent.name), assets.agent.sha256, proxy.trim(), proxyType, assets.agent.signature || '');
      const fu = await api.updateFetch(assets.updater.url, safeName(assets.updater.name), assets.updater.sha256, proxy.trim(), proxyType, assets.updater.signature || '');
      const agentChunks = await readAll(fa.file);
      const updaterChunks = await readAll(fu.file);
      prepared.set(platform, { agent: assets.agent, updater: assets.updater, agentChunks, updaterChunks });
    }
    interface UpdateJob { platform: string; node: HaNode; target: string; bundle: PreparedPlatform }
    const jobs: UpdateJob[] = [];
    for (const [platform, list] of byPlatform) {
      const bundle = prepared.get(platform);
      if (!bundle) continue;
      log(`分发 ${platform} 更新包`);
      for (const n of list) jobs.push({ platform, node: n, target: `${n.ip}:${n.agentPort || 18630}`, bundle });
    }
    let okCount = 0;
    // 节点之间并发分发/重启验证；每个节点内部仍按分片顺序发送，日志只保留平台分发与节点结果
    await Promise.all(jobs.map(async ({ node: n, target, bundle }) => {
      try {
        const agentId = pushId(bundle.agent.name, bundle.agent.sha256);
        const updaterId = pushId(bundle.updater.name, bundle.updater.sha256);
        await pushPackageChunks(target, n.ip, 'agent', agentId, bundle.agentChunks);
        const stA = await api.updateStatus(target);
        await pushPackageChunks(target, n.ip, 'updater', updaterId, bundle.updaterChunks);
        const stU = await api.updateStatus(target);
        let applyErr: unknown = null;
        try {
          await api.updateApply(stA.file, bundle.agent.sha256, latest, stU.file, bundle.updater.sha256, bundle.agent.signature || '', bundle.updater.signature || '', target);
        } catch (e) {
          // apply 会让被更新进程退出，RPC 连接重置属于预期，最终以重启后的版本为准
          applyErr = e;
        }
        let reached = false;
        for (let attempt = 0; attempt < 60; attempt++) {
          await new Promise((resolve) => setTimeout(resolve, attempt === 0 ? 1200 : 1000));
          try {
            const info = await api.infoAt(target, 3000);
            if (String(info?.version || '') === latest) {
              reached = true;
              break;
            }
          } catch { /* agent 重启中，继续等待 */ }
        }
        if (!reached) {
          throw new Error(applyErr ? (applyErr instanceof Error ? applyErr.message : String(applyErr)) : `节点未在预期时间内升级到 ${latest}`);
        }
        log(`节点 ${target} 已移交升级程序并重启成功（目标版本 ${latest}）`);
        // 每个节点一完成就回填版本，下方 Agent 节点列表实时更新，无需等待其余节点
        markNodeVersion(n.ip, n.agentPort || 18630, latest);
        okCount++;
        run.okCount = okCount;
        persistSoon();
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        log(`节点 ${target} 更新失败：${msg}`);
        run.failed = [...run.failed, { target, error: msg }];
        persistSoon();
      }
    }));
    if (prevTarget) {
      try { await api.setTarget(prevTarget); } catch { /* 选中节点重启中 */ }
    }
    await refreshClusterStatus();
    run.state = okCount === targetCount ? 'done' : okCount > 0 ? 'partial' : 'failed';
    run.finishedAt = Date.now();
    persistNow();
    if (okCount === targetCount) MessagePlugin.success(`全部 ${targetCount} 个节点已更新到 ${latest}`);
    else if (okCount) MessagePlugin.warning(`仅 ${okCount}/${targetCount} 个节点更新成功，其余节点可再次点击更新续传`);
    else MessagePlugin.warning('没有节点成功分发更新，请查看日志');
  } catch (e) {
    const msg = e instanceof Error ? e.message : String(e);
    MessagePlugin.error(msg);
    run.state = 'failed';
    run.finishedAt = Date.now();
    persistNow();
  } finally {
    if (prevTarget) {
      try { await api.setTarget(prevTarget); } catch { /* 选中节点重启中 */ }
    }
    updateStore.agentBusy = false;
    persistNow();
  }
}
