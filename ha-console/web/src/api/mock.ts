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
    { id: 'n1', hostname: 'DB-01', ip: '192.168.1.11', os: 'Windows 11', agentVersion: '0.1.0', mssqlVersion: '2019 Standard', mssqlDeployed: true, phase: 'paired', role: 'primary', lagSec: 1, online: true, isLeader: true },
    { id: 'n2', hostname: 'DB-02', ip: '192.168.1.12', os: 'Ubuntu 22.04', agentVersion: '0.1.0', mssqlVersion: '', mssqlDeployed: false, phase: 'paired', role: 'secondary', lagSec: 2, online: true },
    { id: 'n3', hostname: 'DB-03', ip: '192.168.1.13', os: 'Windows 10', agentVersion: '0.1.0', mssqlVersion: '2019 Standard', mssqlDeployed: true, phase: 'paired', role: 'secondary', lagSec: 0, online: false },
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
      { id: 'n4', hostname: 'DB-04', ip: '192.168.1.14', os: 'Windows 11', agentVersion: '0.1.0', mssqlVersion: '', mssqlDeployed: false, phase: 'unpaired', role: 'unknown', lagSec: 0, online: true },
    ];
    case 'cluster.pairCode': return { code: '482917', expiresIn: 300 };
    case 'cluster.join':
      if (String(params?.code) !== '482917' && String(params?.code).length !== 6) throw new Error('验证码错误');
      return cluster;
    case 'cluster.create':
      if (!params?.name) throw new Error('请输入集群名称');
      if (String(params?.password ?? '').length < 4) throw new Error('密码至少4位');
      cluster = { ...cluster, clusterId: params.name, clusterName: params.name, hasPassword: true };
      return cluster;
    case 'cluster.auth':
      if (String(params?.password ?? '').length < 4) throw new Error('集群密码错误');
      return { ok: true };
    case 'cluster.scanLan': {
      const list: ClusterBrief[] = [
        { ip: '127.0.0.1', clusterName: cluster.clusterName, hasPassword: cluster.hasPassword, phase: cluster.phase, nodeCount: cluster.nodes.length, isSelf: true },
        { ip: '192.168.1.12', clusterName: '测试集群', hasPassword: true, phase: 'paired', nodeCount: 2 },
      ];
      return list;
    }
    case 'cluster.probe': {
      const ip = String(params?.ip ?? '').trim() || '192.168.1.12';
      return { ip, clusterName: '测试集群', hasPassword: true, phase: 'paired', nodeCount: 2 } as ClusterBrief;
    }
    case 'cluster.deployNode': {
      const n = cluster.nodes.find((x) => x.id === params?.id);
      if (!n) throw new Error('节点不存在');
      setTimeout(() => {
        n.mssqlDeployed = true; n.mssqlVersion = '2019 Standard';
        emit('cluster.status', cluster);
      }, 1500);
      return cluster;
    }
    case 'cluster.deploy':
      cluster = { ...cluster, phase: 'deploying' };
      emit('cluster.status', cluster);
      setTimeout(() => { cluster = { ...cluster, phase: 'operational' }; emit('cluster.status', cluster); }, 2500);
      return { ok: true };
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
