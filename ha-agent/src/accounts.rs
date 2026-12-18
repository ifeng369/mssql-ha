//! 集群托管 SQL 账号：账号元数据保存于各 agent 数据目录，操作后全网同步。

use std::sync::Arc;

use crate::model::ClusterAccount;
use crate::rpc::AppState;

fn ident(s: &str) -> String { format!("[{}]", s.replace(']', "]]")) }
fn q(s: &str) -> String { s.replace('\'', "''") }

pub fn load_accounts(st: &AppState) -> Vec<ClusterAccount> {
    std::fs::read_to_string(st.data_dir.join("accounts.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_accounts(st: &AppState, list: &[ClusterAccount]) {
    if let Err(e) = crate::util::write_atomic(&st.data_dir.join("accounts.json"), serde_json::to_string_pretty(list).unwrap_or_default().as_bytes()) {
        tracing::error!("save accounts failed: {}", e);
    }
}

pub fn upsert_account(st: &AppState, item: &ClusterAccount) {
    let mut list = load_accounts(st);
    if let Some(ex) = list.iter_mut().find(|a| a.account.eq_ignore_ascii_case(&item.account)) {
        *ex = item.clone();
    } else {
        list.push(item.clone());
    }
    save_accounts(st, &list);
}

pub fn remove_account(st: &AppState, account: &str) {
    let mut list = load_accounts(st);
    list.retain(|a| !a.account.eq_ignore_ascii_case(account));
    save_accounts(st, &list);
}

/// 删除本机所有已加入实例上的账号登录及关联数据库用户
pub async fn delete_local(st: &Arc<AppState>, account: &str, databases: &[String], port_override: Option<u16>) -> Result<(), String> {
    let account = account.trim();
    if account.is_empty() { return Err("账号不能为空".into()); }
    if account.eq_ignore_ascii_case("ha_sys") || account.eq_ignore_ascii_case("ha_admin") {
        return Err("内置账户不能删除".into());
    }
    let acct = ident(account);
    let mut last_err: Option<String> = None;
    for p in local_ports(st, &port_override).await {
        for db in databases {
            let inner = format!(
                "USE {}; IF EXISTS (SELECT 1 FROM sys.database_principals WHERE name=N'{}' AND type IN ('S','U')) DROP USER {};",
                ident(db), q(account), acct
            );
            let stmt = format!(
                "IF DB_ID(N'{}') IS NOT NULL AND DATABASEPROPERTYEX(N'{}','Status')='ONLINE' EXEC(N'{}');",
                q(db), q(db), q(&inner)
            );
            if let Err(e) = exec_sql(st, p, &stmt).await {
                if last_err.is_none() { last_err = Some(e); }
            }
        }
        let stmt = format!("IF EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{}') DROP LOGIN {};", q(account), acct);
        if let Err(e) = exec_sql(st, p, &stmt).await {
            if last_err.is_none() { last_err = Some(e); }
        }
    }
    match last_err { Some(e) => Err(e), None => Ok(()) }
}

/// 执行本地 SQL（优先集群 ha_admin，失败回落 SA 环境变量）
/// 本机需要执行 SQL 的实例端口列表（单 agent 纳管多实例时覆盖所有已加入实例）
async fn local_ports(st: &Arc<AppState>, port_override: &Option<u16>) -> Vec<u16> {
    if let Some(p) = port_override { if *p != 0 { return vec![*p]; } }
    let me = crate::rpc::local_ip();
    let ports: Vec<u16> = {
        let c = st.cluster.read().await;
        let mut seen = std::collections::HashSet::new();
        c.nodes.iter()
            .filter(|n| n.ip == me && (n.agent_port == 0 || n.agent_port == st.port))
            .map(|n| n.mssql.iter().find(|m| m.ok).or_else(|| n.mssql.first()).map(|m| m.port).unwrap_or(0))
            .filter(|p| *p != 0 && seen.insert(*p))
            .collect()
    };
    if ports.is_empty() { vec![crate::sync::local_port(st).await] } else { ports }
}

async fn exec_on_local_ports(st: &Arc<AppState>, port_override: &Option<u16>, sql: &str) -> Result<(), String> {
    let mut last_err: Option<String> = None;
    for p in local_ports(st, port_override).await {
        if let Err(e) = exec_sql(st, p, sql).await { if last_err.is_none() { last_err = Some(e); } }
    }
    match last_err { Some(e) => Err(e), None => Ok(()) }
}

pub async fn exec_sql(st: &Arc<AppState>, port: u16, stmt: &str) -> Result<String, String> {
    let sys_pw = st.ha_sys.read().await.clone();
    let admin_pw = st.ha_admin_pw.read().await.clone();
    let mut last = String::new();
    if !sys_pw.is_empty() {
        match crate::mssql::sql_exec(port, "ha_sys", &sys_pw, stmt).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if !admin_pw.is_empty() {
        match crate::mssql::sql_exec(port, "ha_admin", &admin_pw, stmt).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if let Some(sa) = crate::mssql::sa_password(port).await {
        match crate::mssql::sql_exec(port, "sa", &sa, stmt).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if let Ok(o) = crate::mssql::sql_exec_windows_auth(port, stmt).await { return Ok(o); }
    Err(if last.is_empty() { "缺少数据库凭据".into() } else { last })
}

/// 在指定节点本地实例创建/更新账号，并在所选数据库授权（ro/rw）
pub async fn apply_local(
    st: &Arc<AppState>,
    account: &str,
    databases: &[String],
    permission: &str,
    password: &str,
    port_override: Option<u16>,
) -> Result<(), String> {
    if account.trim().is_empty() { return Err("账号不能为空".into()); }
    if password.is_empty() { return Err("密码不能为空".into()); }
    if account.eq_ignore_ascii_case("ha_sys") || account.eq_ignore_ascii_case("ha_admin") {
        return Err("内置账户请使用专用入口管理".into());
    }
    let mut sql = format!(
        "IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{0}') CREATE LOGIN {1} WITH PASSWORD=N'{2}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; \
         ALTER LOGIN {1} WITH PASSWORD=N'{2}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; \
         ALTER LOGIN {1} ENABLE;",
        q(account), ident(account), q(password)
    );
    for db in databases {
        if db.trim().is_empty() { continue; }
        let dbid = ident(db);
        sql.push_str(&format!(
            " USE {dbid}; \
             IF NOT EXISTS (SELECT 1 FROM sys.database_principals WHERE name=N'{acct}') CREATE USER {acctid} FOR LOGIN {loginid}; \
             ELSE ALTER USER {acctid} WITH LOGIN={loginid}; \
             IF IS_ROLEMEMBER('db_datareader', N'{acct}') = 0 ALTER ROLE db_datareader ADD MEMBER {acctid};",
            dbid = dbid, acct = q(account), acctid = ident(account), loginid = ident(account)
        ));
        if permission == "rw" {
            sql.push_str(&format!(
                " IF IS_ROLEMEMBER('db_datawriter', N'{acct}') = 0 ALTER ROLE db_datawriter ADD MEMBER {acctid};",
                acct = q(account), acctid = ident(account)
            ));
        } else {
            sql.push_str(&format!(
                " IF IS_ROLEMEMBER('db_datawriter', N'{acct}') = 1 ALTER ROLE db_datawriter DROP MEMBER {acctid};",
                acct = q(account), acctid = ident(account)
            ));
        }
    }
    exec_on_local_ports(st, &port_override, &sql).await
}

/// 修改普通账号：可选改密码、关联数据库、只读/读写权限、启用/禁用
pub async fn update_local(
    st: &Arc<AppState>,
    account: &str,
    old_databases: &[String],
    databases: &[String],
    permission: &str,
    enabled: bool,
    password: Option<&str>,
    port_override: Option<u16>,
) -> Result<(), String> {
    if account.trim().is_empty() { return Err("账号不能为空".into()); }
    if account.eq_ignore_ascii_case("ha_sys") || account.eq_ignore_ascii_case("ha_admin") {
        return Err("内置账户请使用重置密码".into());
    }
    if permission != "ro" && permission != "rw" { return Err("权限只能是只读或读写".into()); }
    let acct = ident(account);
    let mut sql = String::new();
    if let Some(pw) = password {
        if !pw.is_empty() {
            sql.push_str(&format!(
                "IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{0}') CREATE LOGIN {1} WITH PASSWORD=N'{2}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; \
                 ALTER LOGIN {1} WITH PASSWORD=N'{2}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; ",
                q(account), acct, q(pw)
            ));
        }
    }
    sql.push_str(&format!("ALTER LOGIN {} {}; ", acct, if enabled { "ENABLE" } else { "DISABLE" }));
    for db in old_databases {
        if db.trim().is_empty() { continue; }
        if !databases.iter().any(|d| d.eq_ignore_ascii_case(db)) {
            sql.push_str(&format!(
                "USE {dbid}; IF USER_ID(N'{acct}') IS NOT NULL DROP USER {acctid}; ",
                dbid = ident(db), acct = q(account), acctid = acct
            ));
        }
    }
    for db in databases {
        if db.trim().is_empty() { continue; }
        let dbid = ident(db);
        sql.push_str(&format!(
            "USE {dbid}; \
             IF NOT EXISTS (SELECT 1 FROM sys.database_principals WHERE name=N'{acct}') CREATE USER {acctid} FOR LOGIN {loginid}; \
             ELSE ALTER USER {acctid} WITH LOGIN={loginid}; \
             IF IS_ROLEMEMBER('db_datareader', N'{acct}') = 0 ALTER ROLE db_datareader ADD MEMBER {acctid};",
            dbid = dbid, acct = q(account), acctid = acct, loginid = acct
        ));
        if permission == "rw" {
            sql.push_str(&format!(
                " IF IS_ROLEMEMBER('db_datawriter', N'{acct}') = 0 ALTER ROLE db_datawriter ADD MEMBER {acctid};",
                acct = q(account), acctid = acct
            ));
        } else {
            sql.push_str(&format!(
                " IF IS_ROLEMEMBER('db_datawriter', N'{acct}') = 1 ALTER ROLE db_datawriter DROP MEMBER {acctid};",
                acct = q(account), acctid = acct
            ));
        }
    }
    exec_on_local_ports(st, &port_override, &sql).await
}

pub async fn reset_login_local(st: &Arc<AppState>, login: &str, new_pw: &str, port_override: Option<u16>) -> Result<(), String> {
    let id = ident(login);
    let sql = format!(
        "IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{0}') CREATE LOGIN {1} WITH PASSWORD=N'{2}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; \
         ALTER LOGIN {1} WITH PASSWORD=N'{2}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; \
         IF IS_SRVROLEMEMBER('sysadmin', N'{0}') = 0 ALTER SERVER ROLE sysadmin ADD MEMBER {1};",
        q(login), id, q(new_pw)
    );
    exec_on_local_ports(st, &port_override, &sql).await
}


