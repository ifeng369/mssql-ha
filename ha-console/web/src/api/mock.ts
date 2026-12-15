import type { BackupFile, BackupPlan, ClusterBrief, ClusterStatus } from '@/types';
import { emit } from './events';

const delay = (ms: number) => new Promise((r) => setTimeout(r, ms));

let plan: BackupPlan = {
  planId: 'bizdb-01', version: 18, fullCron: '0 2 * * *',
  diffHours: 4, logSec: 10, retainFull: 7, retainDiff: 12, retainLog: 288, bandwidthMbps: 200,
};

let cluster: ClusterStatus = {
  clusterId: 'ha-demo', clusterName: '生产集群', hasPassword: true,
  phase: 'paired', term: 7, leaderId: 'n1',
  vipRw: '192.168.1.100', vipRo: '192.168.1.101',
  nodes: [
    { id: 'n1', hostname: 'DB-01', ip: '192.168.16.11', os: 'Windows 11', agentVersion: '0.1.0', mssqlVersion: '2019 Standard', mssqlDeployed: true, phase: 'paired', role: 'primary', lagMs: 1, online: true, isLeader: true },
    { id: 'n2', hostname: 'DB-02', ip: '192.168.1.12', os: 'Ubuntu 22.04', agentVersion: '0.1.0', mssqlVersion: '', mssqlDeployed: false, phase: 'paired', role: 'secondary', lagMs: 2, online: true },
    { id: 'n3', hostname: 'DB-03', ip: '192.168.1.13', os: 'Windows 10', agentVersion: '0.1.0', mssqlVersion: '2019 Standard', mssqlDeployed: true, phase: 'paired', role: 'secondary', lagMs: 0, online: false },
  ],
};

const files: BackupFile[] = [
  { name: 'DB_FULL_20261212_020000.bak', kind: 'FULL', size: 821212312, sha256: 'a1…', mtime: '2026-12-12 02:00:00', nodePresence: { n1: true, n2: true, n3: true } },
  { name: 'DB_LOG_20261212_060010.trn', kind: 'LOG', size: 512000, sha256: 'c3…', mtime: '2026-12-12 06:00:10', nodePresence: { n1: true, n2: true, n3: false } },
];

export async function mockCall(method: string, params: any): Promise<any> {
  await delay(120);
  switch (method) {
    case 'app.info': return { version: '0.1.0', maximized: false };
    case 'cluster.status': return cluster;
    case 'cluster.discover': return [
      { id: 'n4', hostname: 'DB-04', ip: '192.168.1.14', os: 'Windows 11', agentVersion: '0.1.0', mssqlVersion: '', mssqlDeployed: false, phase: 'unpaired', role: 'unknown', lagMs: 0, online: true },
    ];
    case 'cluster.join':
      // 弃用验证码：直接验集群密码并挂到首节点（演示）
      {
        const checks = [{ port: 1433, container: 'mssqlha', login: 'ha_admin', ok: true, message: '账号不存在，已自动创建 ha_admin 并验证通过', version: 'Microsoft SQL Server 2022 (RTM-CU28-GDR)' }];
        cluster = { ...cluster, nodes: cluster.nodes.map((n, i) => (i === 0 ? { ...n, mssql: checks, mssqlDeployed: true, mssqlVersion: '2022', mssqlCheckedAt: new Date().toISOString().slice(0, 19).replace('T', ' '), dbRunning: true } : n)) };
      }
      return cluster;
    case 'cluster.create':
      if (!params?.name) throw new Error('请输入集群名称');
      if (String(params?.password ?? '').length < 4) throw new Error('密码至少4位');
      cluster = { ...cluster, clusterId: params.name, clusterName: params.name, hasPassword: true };
      return cluster;
    case 'cluster.verifyNode': {
      const ip = String(params?.ip ?? '');
      const checks = [{ port: 1433, container: 'mssqlha', login: 'ha_admin', ok: true, message: 'ha_admin 登录成功', version: 'Microsoft SQL Server 2022' }];
      const stamp = new Date().toISOString().slice(0, 19).replace('T', ' ');
      cluster = { ...cluster, nodes: cluster.nodes.map((n) => (n.ip === ip ? { ...n, mssql: checks, mssqlDeployed: true, mssqlVersion: '2022', mssqlCheckedAt: stamp, dbRunning: true, online: true } : n)) };
      return { node: cluster.nodes.find((n) => n.ip === ip), mssql: checks, dbRunning: true };
    }
    case 'cluster.auth':
      if (String(params?.password ?? '').length < 4) throw new Error('集群密码错误');
      return { ok: true };
    case 'cluster.scanLan': {
      await delay(1500); // 演示也模拟真实扫网段耗时，否则 loading 一闪而过看不见
      const list: ClusterBrief[] = [
        { ip: '127.0.0.1', clusterName: cluster.clusterName, hasPassword: cluster.hasPassword, phase: cluster.phase, nodeCount: cluster.nodes.length, isSelf: true, factory: false },
        { ip: '192.168.1.12', clusterName: '', hasPassword: false, phase: 'paired', nodeCount: 1, factory: true },
      ];
      return list;
    }
    case 'cluster.probe': {
      const ip = String(params?.ip ?? '').trim() || '192.168.1.12';
      // 演示：已入集群的地址返回集群摘要，未收录的地址视为待认领节点
      if (ip.startsWith('127.') || ip.startsWith('192.168.16.')) {
        return { ip, clusterId: cluster.clusterId, vip: cluster.vipRw, clusterName: cluster.clusterName, hasPassword: cluster.hasPassword, phase: cluster.phase, nodeCount: cluster.nodes.length, factory: false } as ClusterBrief;
      }
      return { ip, clusterId: '', clusterName: '', hasPassword: false, phase: 'unpaired', nodeCount: 0, factory: true } as ClusterBrief;
    }
    case 'cluster.mssqlSetup':
      return { ok: true, steps: [{ id: 'mode', ok: true, message: '演示：跳过系统配置' }], login: { port: Number(params?.port ?? 1433), container: 'mock', login: String(params?.login ?? 'ha_admin'), ok: true, message: `${String(params?.login ?? 'ha_admin')} 登录成功`, version: 'mock 2019' } };
    case 'cluster.dbInstances':
      return { instances: [
        { id: 'docker:mock1', kind: 'docker', runtime: 'docker', name: 'sql01', ip: '127.0.0.1', containerId: 'abc123', image: 'mcr.microsoft.com/mssql/server', hostPort: 1433, containerPort: 1433, running: true, version: 'SQL Server 2022', selectable: true, note: '' },
        { id: 'podman:mock2', kind: 'podman', runtime: 'podman', name: 'sql02', ip: '127.0.0.1', containerId: 'def456', image: 'mcr.microsoft.com/mssql/server', hostPort: 1434, containerPort: 1433, running: true, version: 'SQL Server 2022', selectable: true, note: '' },
        { id: 'native:MSSQLSERVER', kind: 'native', runtime: '', name: 'MSSQLSERVER', ip: '127.0.0.1', containerId: '', image: '', hostPort: 1433, containerPort: 1433, running: true, version: 'SQL Server 2019', selectable: true, note: '' },
      ] };
    case 'cluster.failover':
      return cluster;
    case 'backup.plan': return { ...plan };
    case 'backup.savePlan': plan = { ...(params as BackupPlan), version: plan.version + 1 }; return { ...plan };
    case 'backup.files': return files;
    case 'backup.download': {
      const name = String(params?.name ?? 'backup.bak');
      const text = `MSSQLHA mock backup file: ${name}\ncluster=${cluster.clusterId}\n`;
      const b64 = btoa(unescape(encodeURIComponent(text)));
      return { name, size: text.length, sha256: 'mock', base64: b64 };
    }
    case 'logs.read': return { lines: [{ time: '09:12:01', level: 'I', message: 'ha-agent ready, term=7 leader=n1' }] };
    case 'app.update.check': return {
      current: '0.1.0', latest: '0.2.0', hasUpdate: true, notes: '演示：修复配对与部署问题',
      agent: { name: 'ha-agent-windows-x64.exe', url: 'https://example.invalid/ha-agent.exe', size: 12345678, sha256: 'mock' },
      updater: { name: 'ha-updater-windows-x64.exe', url: 'https://example.invalid/ha-updater.exe', size: 654321, sha256: 'mock' },
      console: { name: 'MssqlHA-console-windows-x64.exe', url: 'https://example.invalid/console.exe', size: 23456789, sha256: 'mock' },
    };
    case 'app.update.status': return { current: '0.1.0', phase: 'idle', received: 0, total: 0, file: '', error: '' };
    case 'app.update.download': return { file: 'C:\\Temp\\ha-agent.exe', received: params?.size ?? 0 };
    case 'app.update.push': return { received: (params?.index ?? 0) + 1, total: params?.total ?? 1 };
    case 'app.update.apply': return { ok: true, log: 'C:\\Temp\\mssqlha-update.log' };
    case 'app.update.read': return { base64: '', eof: true, size: 0 };
    default: return { ok: true };
  }
}
