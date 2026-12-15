# ha-agent（Rust 单二进制，后台服务）

`ha-console` 只调 `POST http://127.0.0.1:18630/rpc`，本 agent 实现全部业务方法。
Win 跑成 Service（nssm/sc），Linux 跑成 systemd，开机自启，无需登录。

## 运行

```powershell
cd ha-agent
cargo run -- serve --port 18630
cargo run -- pair-code   # 本机生成6位配对码（需本机管理员）
cargo run -- status      # 本机状态速查
```

数据目录：`%LOCALAPPDATA%/MssqlHA` / `~/.local/share/mssqlha` 下 `cluster.json plan.json pair.json`。

## 已实现（骨架 V0.1）

- `app.info / cluster.status / cluster.discover / cluster.pairCode / cluster.join`
- `cluster.deploy` 联合部署屏障（precheck→mssql→repl→vip→backup→elect，失败回滚 paired）
- `cluster.mssqlSetup` 手动装好的 MSSQL 自动配置（SA 启用+密码、TCP、服务重启、防火墙、验登录；容器版跳过系统配置直接验）
- `cluster.failover / backup.plan / backup.savePlan(version+1广播) / backup.files / logs.read`
- 配对码：6位、5分钟过期、错3次锁1分钟、绑定机器指纹
- 发现：UDP 18631 广播 + 手动 IP 直连（mDNS 下一版）
